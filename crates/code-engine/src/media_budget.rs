//! Keeps the media bytes of a request small. Dropped media stays dropped: the text that
//! stands for it is recorded in the session, so every later request, also after a resume,
//! repeats the same bytes.
use crate::{Control, State, attachments, model, schema::*};
use code_config::Modality;
use std::collections::BTreeMap;

/// Encoded media bytes above which a request drops its older media.
const BUDGET: u64 = 4 * 1024 * 1024;
/// Bytes of a whole request, until the provider rejects a smaller one.
const REQUEST_LIMIT: u64 = 5 * 1024 * 1024;
/// However much text a request has, its media budget stops shrinking here.
const MIN_BUDGET: u64 = 512 * 1024;
/// Newest media kept when older ones are dropped, as long as they fit half the budget.
const KEEP: usize = 3;
/// The same after the provider rejected the request.
const KEEP_REJECTED: usize = 2;
/// How long the longest prompt cache (`promptCaching: 1h`) lives.
const LONG_TTL: u64 = 3600;

/// What was tried to make one request fit. A reply starts over.
#[derive(Clone, Copy, Default, PartialEq)]
pub(crate) enum Recovery {
    #[default]
    Untried,
    Shed,
    Compacted,
}
struct Item {
    attachment: Attachment,
    /// Its event in the history.
    event: usize,
    /// Size as base64 in the request.
    bytes: u64,
    /// The model replied since it was added.
    seen: bool,
    /// User turns that began since it was added.
    age: u64,
}

/// Attachments sent as bytes, oldest first.
fn items(history: &mut [HistoryEvent], assets: &std::path::Path) -> Vec<Item> {
    let last_reply = history
        .iter()
        .rposition(|e| matches!(e, HistoryEvent::Assistant { .. }));
    let mut out: Vec<Item> = vec![];
    let (mut turn, mut answered) = (0, true);
    for (index, event) in history.iter_mut().enumerate() {
        match event {
            // A message during a turn belongs to it.
            HistoryEvent::User { .. } if answered => (turn, answered) = (turn + 1, false),
            HistoryEvent::Assistant {
                tool_calls, status, ..
            } => {
                use CompletionStatus::{EndTurn, Filtered, Refusal};
                answered = tool_calls.is_empty() && matches!(status, EndTurn | Refusal | Filtered)
            }
            _ => {}
        }
        for attachment in event.attachments_mut().filter(|a| a.placeholder.is_none()) {
            let Ok(bytes) = attachments::read(Some(assets), attachment) else {
                continue;
            };
            if !attachments::sent_as_text(&bytes) {
                out.push(Item {
                    attachment: attachment.clone(),
                    event: index,
                    bytes: (bytes.len() as u64).div_ceil(3) * 4,
                    seen: last_reply.is_some_and(|last| index < last),
                    age: turn,
                });
            }
        }
    }
    for item in &mut out {
        item.age = turn - item.age;
    }
    out
}
/// Splits off the items that were in the context long enough: those of earlier turns once
/// the prompt cache has `expired`, or else, when one reached `keep` turns, all that reached
/// half of that, so that the next ones do not cost another prefix right away.
fn overdue(items: Vec<Item>, keep: u64, expired: bool) -> (Vec<Item>, Vec<Item>) {
    let least = if expired {
        1
    } else if items.iter().any(|item| item.seen && item.age >= keep) {
        keep.div_ceil(2)
    } else {
        return (vec![], items);
    };
    let kept: std::collections::BTreeSet<_> = items
        .iter()
        .filter(|item| !item.seen || item.age < least)
        .map(|item| item.attachment.path.clone())
        .collect();
    items
        .into_iter()
        .partition(|item| !kept.contains(&item.attachment.path))
}
/// The items to drop: all but the newest `keep` that fit `bytes`, and at least one.
fn excess(items: &[Item], keep: usize, bytes: u64, keep_unseen: bool) -> Vec<&Item> {
    let (mut kept, mut total, mut full) = (0, 0, false);
    let mut out: Vec<&Item> = vec![];
    let mut paths = std::collections::BTreeSet::new();
    for item in items.iter().rev() {
        let protected = keep_unseen && !item.seen;
        full |= !protected && kept > 0 && (kept >= keep || total + item.bytes > bytes);
        if full && !protected {
            out.push(item);
        } else {
            kept += 1;
            total += item.bytes;
            paths.insert(&item.attachment.path);
        }
    }
    // A placeholder stands for its asset wherever it occurs.
    out.retain(|item| !paths.contains(&item.attachment.path));
    out
}
fn bytes(items: &[Item]) -> u64 {
    items.iter().map(|i| i.bytes).sum()
}
/// Size of `request` as sent upstream, `media` bytes of it media.
fn request_bytes(model: &model::Model, request: &model::PreparedRequest, media: u64) -> u64 {
    // A command provider's wrapper encodes the media itself.
    let added = match model.wire() {
        code_config::ProviderType::Command => media,
        _ => 0,
    };
    request.body.len() as u64 + added
}
fn first_line(error: &EngineError) -> &str {
    error.message.lines().next().unwrap_or_default()
}
/// The error of a request that recovery could not make fit.
pub(crate) fn overflow(error: &EngineError, why: &str) -> EngineError {
    EngineError {
        message: format!(
            "{}; {why}. Use /compact with a narrower focus, or start a new session",
            error.message
        ),
        ..error.clone()
    }
}
impl Control {
    /// Media bytes that `request`, with `media` bytes of it now, may carry.
    fn media_budget(
        &self,
        model: &model::Model,
        request: &model::PreparedRequest,
        media: u64,
    ) -> u64 {
        let other = request_bytes(model, request, media).saturating_sub(media);
        self.request_limits
            .get(&model.id())
            .min(REQUEST_LIMIT)
            .saturating_sub(other)
            .clamp(MIN_BUDGET, BUDGET)
    }
    fn placeholder(&self, item: &Item) -> String {
        let attachment = &item.attachment;
        let kind = match attachments::modality(attachment) {
            Some(Modality::Image) => "Image",
            Some(Modality::Pdf) => "PDF",
            Some(Modality::Audio) => "Audio",
            Some(Modality::Video) => "Video",
            _ => "File",
        };
        let assets = self.journal.lock().unwrap().dir.join("assets");
        let time = std::fs::metadata(assets.join(&attachment.path))
            .and_then(|m| m.modified())
            .map(|t| {
                chrono::DateTime::<chrono::Local>::from(t)
                    .format(" %H:%M")
                    .to_string()
            })
            .unwrap_or_default();
        let (verb, again) = if item.seen {
            ("viewed", "view it again if a detail is missing")
        } else {
            ("added", "you have not seen it; view it alone")
        };
        let shown = match self.description(attachment) {
            Some(description) => format!(": {description}"),
            None => " was left out to keep the request small".into(),
        };
        format!(
            "[{kind} {} ({verb}{time}){shown}; {again} (attachment {}).]",
            attachment.name, attachment.path
        )
    }
}
impl State {
    /// Replaces all media in `history`, which is about to become a summary or its tail.
    pub(crate) fn without_media(&self, history: &mut [HistoryEvent]) {
        let assets = self.control.journal.lock().unwrap().dir.join("assets");
        let placeholders: BTreeMap<_, _> = items(history, &assets)
            .iter()
            .map(|item| (item.attachment.path.clone(), self.control.placeholder(item)))
            .collect();
        drop_media(history, &placeholders);
    }
    /// Drops media that stayed long enough, and media above what the provider takes, down
    /// to half of it so that many later requests keep the prefix. Once the provider's prompt
    /// cache has expired anyway, half of that is enough to drop some. Media the model has
    /// not seen yet stays. Returns whether `request` has to be prepared again.
    pub(crate) fn fit_media_budget(
        &mut self,
        model: &model::Model,
        request: &model::PreparedRequest,
    ) -> Result<bool, EngineError> {
        let items = self.media();
        let total = bytes(&items);
        let budget = self.control.media_budget(model, request, total);
        let media = items.iter().map(|item| (&item.attachment, item.event));
        self.describe_media(model, media, total >= budget / 2);
        let expired = items.iter().any(|item| item.seen) && self.cache_expired(model);
        let keep = self.store.config().keep_asset_turns(&model.config);
        let (old, items) = overdue(items, keep, expired);
        // What was in an earlier request had its chance to be described.
        let seen: u64 = items.iter().filter(|i| i.seen).map(|i| i.bytes).sum();
        let mut out: Vec<_> = old.iter().collect();
        if seen > budget / 2 && expired {
            out.extend(excess(&items, KEEP, budget / 4, true));
        } else if bytes(&items) > budget {
            out.extend(excess(&items, KEEP, budget / 2, true));
        }
        Ok(self.shed(out)? > 0)
    }
    /// Whether the provider has forgotten this agent's last request.
    pub(crate) fn cache_expired(&self, model: &model::Model) -> bool {
        let mut ttl = model.config.cache_ttl_secs.unwrap_or(300);
        if model.caching() == code_config::PromptCaching::OneHour {
            ttl = ttl.max(LONG_TTL);
        }
        let journal = self.control.journal.lock().unwrap();
        journal.idle_for(&self.agent_id, ttl)
    }
    fn media(&self) -> Vec<Item> {
        let assets = self.control.journal.lock().unwrap().dir.join("assets");
        items(&mut self.history(), &assets)
    }
    /// Returns the number of media dropped.
    fn shed(&mut self, items: Vec<&Item>) -> Result<usize, EngineError> {
        if items.is_empty() {
            return Ok(0);
        }
        let placeholders = items
            .iter()
            .map(|item| (item.attachment.path.clone(), self.control.placeholder(item)))
            .collect();
        self.drop_media(placeholders)?;
        Ok(items.len())
    }
    /// Sends each text instead of its asset from now on.
    pub(crate) fn drop_media(
        &mut self,
        placeholders: BTreeMap<String, String>,
    ) -> Result<(), EngineError> {
        self.control
            .commit(&self.agent_id, HistoryEvent::MediaShed { placeholders })?;
        self.anchor = None;
        self.continuing = false;
        if self.agent_id == "root" {
            *self.control.last_root_request.lock().unwrap() = None;
        }
        Ok(())
    }
    /// What to do about a request that does not fit: older media is dropped here and
    /// `Shed` returned, then comes `Compacted`, then the error.
    pub(crate) fn recover_overflow(
        &mut self,
        tried: Recovery,
        error: &EngineError,
        model: &model::Model,
        request: &model::PreparedRequest,
        revision: &str,
    ) -> Result<Recovery, EngineError> {
        self.control.learn_window(&model.id(), error.context_limit);
        if tried == Recovery::Compacted {
            return Err(overflow(
                error,
                "it still does not fit after automatic compaction",
            ));
        }
        let items = self.media();
        let total = bytes(&items);
        if model::command::is_too_large(&error.message) {
            let sent = request_bytes(model, request, total);
            self.control
                .request_limits
                .rejected(&model.id(), sent, revision);
        }
        if tried == Recovery::Untried {
            let budget = self.control.media_budget(model, request, total);
            let dropped = self.shed(excess(&items, KEEP_REJECTED, budget / 2, false))?;
            if dropped > 0 {
                self.retry_notice(format!(
                    "{}; left out {dropped} older media, sending again",
                    first_line(error)
                ));
                return Ok(Recovery::Shed);
            }
        }
        self.retry_notice(format!("{}; compacting", first_line(error)));
        Ok(Recovery::Compacted)
    }
    fn retry_notice(&self, reason: String) {
        self.control
            .emit_for(&self.agent_id, EngineEvent::StreamReset { attempt: 0 });
        self.control.emit_for(
            &self.agent_id,
            EngineEvent::Retry {
                attempt: 1,
                delay_ms: 0,
                reason: Some(reason),
            },
        );
    }
}
#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::Session;
    use serde_json::{Value, json};
    use std::path::{Path, PathBuf};

    /// A model that answers "done", after reading e1.png, e2.png, … when asked to "read N". It
    /// rejects more than `limit` media bytes or `text` message bytes, and everything but compaction when it is 0.
    /// With `long` its first handoff is, and with `fill` a bounded one fills its bound. It describes images only if `describe` exists. Its other requests land in `requests/`, one file each.
    const ADAPTER: &str = r#"cat > /dev/null; cd "$0"
if grep -q "Describe the attached" "$1"; then [ -e describe ] && [ -n "$3" ] && cat "$1" >> asked && grep -q "You describe files" "$4" || exit 1; printf '%s\n' '{"type":"text","delta":"A red\nchart."}' '{"type":"usage","inputTokens":7,"outputTokens":1}' '{"type":"done","stopReason":"end_turn"}'; exit; fi
n=$(ls requests | wc -l); cp "$1" "requests/$(printf %03d "$n")"
if [ "$(wc -c < "$1")" -gt "$(cat text 2>/dev/null || echo 1000000)" ] && ! { [ -e long ] && grep -q "TRANSCRIPT DATA" "$1"; }; then printf '%s\n' '{"type":"error","kind":"context_overflow","message":"request too large (HTTP 413)"}'; exit 1; fi
if grep -q "TRANSCRIPT DATA" "$1"; then ls "$2" > compacted; if [ -e fill ] && grep -q "Keep the whole handoff" "$1"; then bound=$(sed 's/.*Keep the whole handoff under \([0-9]*\) .*/\1/' "$1"); printf '{"type":"text","delta":"Objective: %s\\nDecisions and constraints: d\\nCompleted work and evidence: c\\nFiles and important facts: f\\nUnfinished work and next steps: u"}\n{"type":"done","stopReason":"end_turn"}\n' "$(yes FILLED | head -c $((bound - 300)) | tr '\n' ' ')"; exit; fi; if [ -e long ] && ! grep -q "Keep the whole handoff" "$1"; then printf '{"type":"text","delta":"Objective: %s\\nDecisions and constraints: d\\nCompleted work and evidence: c\\nFiles and important facts: f\\nUnfinished work and next steps: u"}\n{"type":"done","stopReason":"end_turn"}\n' "$(yes PADDING | head -c 90000 | tr '\n' ' ')"; exit; fi; printf '%s\n' '{"type":"text","delta":"Objective: o\nDecisions and constraints: d\nCompleted work and evidence: c\nFiles and important facts: f\nUnfinished work and next steps: u"}' '{"type":"done","stopReason":"end_turn"}'; exit; fi
size=$(cat "$2"/* 2>/dev/null | wc -c); limit=$(cat limit)
if [ "$limit" = 0 ] || [ "$size" -gt "$limit" ]; then printf '%s\n' '{"type":"error","kind":"bad_request","message":"request too large (HTTP 413)"}'; exit 1; fi
if [ -e call ]; then cat call; rm call; printf '%s\n' '{"type":"done","stopReason":"tool_use"}'; exit; fi
next=$(cat next)
if [ -e "e$next.png" ]; then echo $((next+1)) > next; printf '%s\n' '{"type":"tool_call","id":"c'$next'","name":"read_image","arguments":{"path":"e'$next'.png"}}' '{"type":"done","stopReason":"tool_use"}'; exit; fi
printf '%s\n' '{"type":"text","delta":"done"}' '{"type":"done","stopReason":"end_turn"}'"#;

    fn workspace(limit: u64) -> (tempfile::TempDir, PathBuf) {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        std::fs::create_dir_all(root.join("config/providers")).unwrap();
        std::fs::create_dir(root.join("requests")).unwrap();
        std::fs::write(root.join("limit"), limit.to_string()).unwrap();
        std::fs::write(root.join("next"), "1").unwrap();
        std::fs::write(
            root.join("config/config.json"),
            crate::test_support::session_config(
                json!({"defaultModel":"mb/m","permissions":{"mode":"yolo"}}),
            )
            .to_string(),
        )
        .unwrap();
        std::fs::write(
            root.join("config/providers/mb.json"),
            json!({"type":"command","command":{"argv":["sh","-c",ADAPTER,&root,"{messagesFile}","{attachmentsDir}","{permissionMode}","{systemPromptFile}"],"output":"jsonl"},
                "models":{"m":{"capabilities":{"input":["text","image"],"output":["text"],"tools":true}},"eyes":{"capabilities":{"input":["text","image"],"output":["text"]}}}})
            .to_string(),
        )
        .unwrap();
        (temp, root)
    }
    fn merge(path: PathBuf, more: Value) {
        let mut value: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        for (key, more) in more.as_object().unwrap() {
            value[key] = more.clone();
        }
        std::fs::write(path, value.to_string()).unwrap();
    }
    fn configure(root: &Path, more: Value) {
        merge(root.join("config/config.json"), more);
    }
    fn configure_provider(root: &Path, more: Value) {
        merge(root.join("config/providers/mb.json"), more);
    }
    fn store(root: &Path) -> code_config::ConfigStore {
        code_config::ConfigStore::load(code_config::Directories {
            config: root.join("config"),
            data: root.join("data"),
            cache: root.join("cache"),
        })
        .unwrap()
    }
    fn session(root: &Path) -> Session {
        let session = Session::create(store(root), root.to_owned(), Default::default()).unwrap();
        // A named session makes no title requests.
        session.rename("t").unwrap();
        session
    }
    /// Pixels that do not compress: about 12 KB as PNG.
    fn images(root: &Path, count: u32) {
        let mut seed = 1u32;
        for n in 1..=count {
            let image = image::RgbImage::from_fn(64, 64, |_, _| {
                image::Rgb(std::array::from_fn(|_| {
                    seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
                    (seed >> 24) as u8
                }))
            });
            image.save(root.join(format!("e{n}.png"))).unwrap();
        }
    }
    #[derive(Default)]
    struct Turn {
        retries: Vec<String>,
        error: Option<EngineError>,
        stop: String,
    }
    async fn turn(session: &Session, attachments: Vec<Attachment>) -> Turn {
        say(session, "go", attachments).await
    }
    async fn say(session: &Session, text: &str, attachments: Vec<Attachment>) -> Turn {
        let mut out = Turn::default();
        let mut events = session.send_with_attachments(text, attachments);
        while let Some(event) = events.recv().await {
            match event {
                EngineEvent::Retry { reason, .. } => out.retries.extend(reason),
                EngineEvent::Error { error } => out.error = Some(error),
                EngineEvent::TurnEnd { stop_reason } => {
                    out.stop = stop_reason;
                    break;
                }
                _ => {}
            }
        }
        out
    }
    fn requests(root: &Path) -> Vec<String> {
        let mut paths: Vec<_> = std::fs::read_dir(root.join("requests"))
            .unwrap()
            .map(|e| e.unwrap().path())
            .collect();
        paths.sort();
        paths
            .iter()
            .map(|p| std::fs::read_to_string(p).unwrap())
            .collect()
    }
    fn dropped(request: &str) -> usize {
        request.matches("was left out").count()
    }
    /// Every request repeats the bytes before it.
    fn assert_prefixes(requests: &[String]) {
        for pair in requests.windows(2) {
            let earlier = pair[0].strip_suffix(']').unwrap();
            assert!(pair[1].starts_with(earlier), "{}\n{}", pair[0], pair[1]);
        }
    }

    #[tokio::test]
    async fn a_rejected_request_drops_older_images_within_the_turn() {
        let (_temp, root) = workspace(40_000);
        configure(&root, json!({"assets":{"keepTurns":9}}));
        images(&root, 4);
        let current = session(&root);
        let result = turn(&current, vec![]).await;
        assert!(result.error.is_none(), "{:?}", result.error);
        assert_eq!(result.stop, "end_turn");
        assert_eq!(result.retries.len(), 1, "{:?}", result.retries);
        assert!(result.retries[0].contains("left out 2 older media"));
        let sent = requests(&root);
        // Four reads, the rejected request and its repeat.
        assert_eq!(sent.len(), 6);
        assert_eq!(dropped(&sent[4]), 0);
        assert_eq!(dropped(&sent[5]), 2);
        assert!(sent[5].contains("[Image e1.png (viewed "));
        assert!(sent[5].contains("[Image e2.png (viewed "));
        // Later turns, also after a resume, keep the new prefix byte for byte.
        turn(&current, vec![]).await;
        turn(&current, vec![]).await;
        let id = current.id();
        let limit = current.control.request_limits.get("mb/m");
        current.shutdown().await.unwrap();
        drop(current);
        let resumed = Session::resume(store(&root), &id, Default::default()).unwrap();
        turn(&resumed, vec![]).await;
        assert_eq!(resumed.control.request_limits.get("mb/m"), limit);
        assert!(limit < u64::MAX);
        resumed.shutdown().await.unwrap();
        let sent = requests(&root);
        assert_eq!(sent.len(), 9);
        assert_prefixes(&sent[5..]);
        assert_prefixes(&sent[..5]);
        assert!(sent[5..].iter().all(|r| dropped(r) == 2));
    }

    #[tokio::test]
    async fn the_budget_drops_media_in_batches() {
        let (_temp, root) = workspace(1 << 40);
        let current = session(&root);
        let mut png = b"\x89PNG\r\n\x1a\n".to_vec();
        png.resize(1_200_000, 0);
        for _ in 0..5 {
            let image = current.attach_bytes("shot.png", "image/png", &png).unwrap();
            let result = turn(&current, vec![image]).await;
            assert!(result.error.is_none(), "{:?}", result.error);
        }
        let sent = requests(&root);
        assert_eq!(
            sent.iter().map(|r| dropped(r)).collect::<Vec<_>>(),
            [0, 0, 2, 2, 4]
        );
        assert_prefixes(&sent[..2]);
        assert_prefixes(&sent[2..4]);
        current.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn a_dropped_image_becomes_its_description() {
        let (_temp, root) = workspace(1 << 40);
        describes(&root).await;
        // A provider that keeps the conversation itself.
        let (_temp, root) = workspace(1 << 40);
        let path = root.join("config/providers/mb.json");
        let mut provider: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        provider["command"]["history"] = json!("latest");
        std::fs::write(&path, provider.to_string()).unwrap();
        describes(&root).await;
    }
    async fn describes(root: &Path) {
        std::fs::write(root.join("describe"), "").unwrap();
        let current = session(root);
        let mut png = b"\x89PNG\r\n\x1a\n".to_vec();
        png.resize(1_200_000, 0);
        let mut images = vec![];
        for count in 1..=3 {
            let image = current.attach_bytes("shot.png", "image/png", &png).unwrap();
            images.push(image.clone());
            turn(&current, vec![image.clone()]).await;
            // One image is less than half of the budget.
            if count == 1 {
                assert!(current.control.described.lock().unwrap().is_empty());
                continue;
            }
            for image in &images {
                described(&current, image).await;
            }
        }
        assert_eq!(describers(&current), ["mb/m", "mb/m", "mb/m"]);
        // What is learned after a drop changes nothing.
        for image in &images {
            let event = HistoryEvent::MediaDescribed {
                path: image.path.clone(),
                description: "other".into(),
            };
            current.control.commit("root", event).unwrap();
        }
        turn(&current, vec![]).await;
        let id = current.id();
        current.shutdown().await.unwrap();
        drop(current);
        let resumed = Session::resume(store(root), &id, Default::default()).unwrap();
        assert!(
            images
                .iter()
                .all(|i| resumed.control.description(i).is_some())
        );
        turn(&resumed, vec![]).await;
        resumed.shutdown().await.unwrap();
        let sent = requests(root);
        let shown = |r: &String| {
            r.matches("): A red chart.; view it again if a detail is missing")
                .count()
        };
        assert_eq!(sent.iter().map(shown).collect::<Vec<_>>(), [0, 0, 2, 2, 2]);
        assert!(sent.iter().all(|r| !r.contains("other")));
        assert_prefixes(&sent[..2]);
        assert_prefixes(&sent[2..]);
    }

    async fn described(session: &Session, image: &Attachment) {
        let described = async {
            while session.control.description(image).is_none() {
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        };
        tokio::time::timeout(std::time::Duration::from_secs(20), described)
            .await
            .unwrap();
    }
    /// The models of the description calls.
    fn describers(session: &Session) -> Vec<String> {
        let journal = session.control.journal.lock().unwrap();
        let usage = journal.histories["root"].iter().filter_map(|e| match e {
            HistoryEvent::Usage { usage } if usage.kind == "describe" => Some(usage),
            _ => None,
        });
        // A call that yields to another test's agent reports nothing.
        usage
            .filter(|usage| usage.tokens.input_tokens == Some(7))
            .map(|usage| usage.model.clone())
            .collect()
    }

    #[tokio::test]
    async fn a_helper_describes_every_image_for_its_purpose() {
        let (_temp, root) = workspace(1 << 40);
        std::fs::write(root.join("describe"), "").unwrap();
        std::fs::write(
            root.join("config/config.json"),
            crate::test_support::session_config(
                json!({"defaultModel":"mb/m","permissions":{"mode":"yolo"},"helperModels":{"image":"mb/eyes"}}),
            )
            .to_string(),
        )
        .unwrap();
        images(&root, 1);
        let current = session(&root);
        say(&current, "find the \"overlap\"", vec![]).await;
        let image = {
            let mut history = current.control.journal.lock().unwrap().histories["root"].clone();
            let mut images = history.iter_mut().flat_map(HistoryEvent::attachments_mut);
            images.next().unwrap().clone()
        };
        described(&current, &image).await;
        assert_eq!(describers(&current), ["mb/eyes"]);
        let asked: Value =
            serde_json::from_slice(&std::fs::read(root.join("asked")).unwrap()).unwrap();
        let text = asked[0]["text"].as_str().unwrap();
        let quoted = text.split("quoted as data:\n").nth(1).unwrap();
        let quoted: Value = serde_json::from_str(quoted.lines().next().unwrap()).unwrap();
        let request = quoted["userRequest"].as_str().unwrap();
        assert!(request.starts_with("find the \"overlap\""), "{request}");
        assert_eq!(quoted["toolCall"]["name"], "read_image");
        let arguments = quoted["toolCall"]["arguments"].as_str().unwrap();
        assert!(arguments.contains("e1.png"), "{arguments}");
        current.shutdown().await.unwrap();
    }

    /// Media of earlier turns is dropped once the cache has expired, not before.
    #[tokio::test]
    async fn an_expired_cache_is_used_to_drop_media() {
        for resume in [false, true] {
            let (_temp, root) = workspace(1 << 40);
            configure_provider(&root, json!({"cacheTtlSecs":300}));
            let mut current = session(&root);
            let mut png = b"\x89PNG\r\n\x1a\n".to_vec();
            png.resize(1_200_000, 0);
            for _ in 0..2 {
                let image = current.attach_bytes("shot.png", "image/png", &png).unwrap();
                turn(&current, vec![image]).await;
            }
            current
                .control
                .journal
                .lock()
                .unwrap()
                .backdate_use_for_test(std::time::Duration::from_secs(600));
            for again in [resume, false, true] {
                if again {
                    let id = current.id();
                    current.shutdown().await.unwrap();
                    drop(current);
                    current = Session::resume(store(&root), &id, Default::default()).unwrap();
                }
                turn(&current, vec![]).await;
            }
            let sent = requests(&root);
            assert_eq!(
                sent.iter().map(|r| dropped(r)).collect::<Vec<_>>(),
                [0, 0, 2, 2, 2]
            );
            assert_prefixes(&sent[..2]);
            assert_prefixes(&sent[2..]);
            current.shutdown().await.unwrap();
        }
    }

    /// What the current turn works with stays, up to half of the budget.
    #[tokio::test]
    async fn an_expired_cache_drops_media_of_the_turn_above_half_the_budget() {
        let (_temp, root) = workspace(1 << 40);
        configure_provider(&root, json!({"cacheTtlSecs":300}));
        let current = session(&root);
        let mut png = b"\x89PNG\r\n\x1a\n".to_vec();
        png.resize(1_200_000, 0);
        let attach = || current.attach_bytes("shot.png", "image/png", &png).unwrap();
        let attachments = vec![attach(), attach()];
        turn(&current, attachments).await;
        let mut state = current.state.lock().await;
        let mut history = state.history();
        // The turn is not answered yet.
        for event in &mut history {
            if let HistoryEvent::Assistant { status, .. } = event {
                *status = CompletionStatus::ToolUse;
            }
        }
        let reason = "test".into();
        let event = HistoryEvent::HistoryReplace { history, reason };
        current.control.commit("root", event).unwrap();
        let model = state.model().unwrap();
        let request = state.prepare(&model, &[], &state.history()).unwrap();
        assert!(!state.fit_media_budget(&model, &request).unwrap());
        current
            .control
            .journal
            .lock()
            .unwrap()
            .backdate_use_for_test(std::time::Duration::from_secs(600));
        assert!(state.fit_media_budget(&model, &request).unwrap());
        assert_eq!(state.media().len(), 1);
        assert!(!state.fit_media_budget(&model, &request).unwrap());
        drop(state);
        current.shutdown().await.unwrap();
    }

    /// What an agent does not release leaves with the end of its window.
    #[tokio::test]
    async fn media_leaves_after_some_turns() {
        for (global, model, kept) in [(None, None, 3), (Some(1), None, 1), (Some(1), Some(2), 2)] {
            let (_temp, root) = workspace(1 << 40);
            let settings = |keep: Option<u64>| keep.map_or(json!({}), |n| json!({"keepTurns":n}));
            configure(&root, json!({"assets":settings(global)}));
            configure_provider(
                &root,
                json!({"models":{"m":{"assets":settings(model),"capabilities":{"input":["text","image","pdf"],"output":["text"],"tools":true}}}}),
            );
            let mut current = session(&root);
            let image = current
                .attach_bytes("a.png", "image/png", b"\x89PNG\r\n\x1a\n\0")
                .unwrap();
            let pdf = current
                .attach_bytes("a.pdf", "application/pdf", b"%PDF-\xff")
                .unwrap();
            turn(&current, vec![image, pdf]).await;
            for n in 1..=kept + 2 {
                if n >= kept {
                    let id = current.id();
                    current.shutdown().await.unwrap();
                    drop(current);
                    current = Session::resume(store(&root), &id, Default::default()).unwrap();
                }
                turn(&current, vec![]).await;
            }
            let sent = requests(&root);
            let expected: Vec<_> = (0..sent.len())
                .map(|n| if n < kept { 0 } else { 2 })
                .collect();
            assert_eq!(
                sent.iter().map(|r| dropped(r)).collect::<Vec<_>>(),
                expected
            );
            assert!(sent[kept].contains("[PDF a.pdf (viewed "));
            assert_prefixes(&sent[..kept]);
            assert_prefixes(&sent[kept..]);
            current.shutdown().await.unwrap();
        }
    }

    #[test]
    fn one_turn_takes_media_of_half_the_window_along() {
        let item = |age, seen| Item {
            attachment: Attachment {
                path: format!("{age}"),
                name: "a".into(),
                mime_type: "image/png".into(),
                placeholder: None,
            },
            event: 0,
            bytes: 10,
            seen,
            age,
        };
        let items = |ages: &[u64]| ages.iter().map(|age| item(*age, *age > 0)).collect();
        let ages = |expired, list: &[u64]| -> Vec<_> {
            let (out, _) = overdue(items(list), 3, expired);
            out.iter().map(|item| item.age).collect()
        };
        assert!(ages(false, &[2, 1, 0]).is_empty());
        assert_eq!(ages(false, &[3, 2, 1, 0]), [3, 2]);
        assert_eq!(ages(true, &[2, 1, 0]), [2, 1]);
    }

    #[tokio::test]
    async fn a_note_stands_for_a_released_file() {
        let (_temp, root) = workspace(1 << 40);
        configure(&root, json!({"assets":{"keepTurns":9}}));
        images(&root, 1);
        std::fs::write(root.join("next"), "2").unwrap();
        let mut current = session(&root);
        let calls = std::cell::Cell::new(0);
        let script = |code: String| {
            calls.set(calls.get() + 1);
            let call = json!({"type":"tool_call","id":format!("s{}", calls.get()),"name":"script","arguments":{"code":code}});
            std::fs::write(root.join("call"), format!("{call}\n")).unwrap();
        };
        let live = |request: &str| {
            let messages: Value = serde_json::from_str(request).unwrap();
            let messages = messages.as_array().unwrap().clone();
            messages
                .iter()
                .filter_map(|m| m["attachments"].as_array())
                .map(Vec::len)
                .sum::<usize>()
        };
        let image = current.attach_file(root.join("e1.png")).unwrap();
        let id = image.path.clone();
        turn(&current, vec![image.clone()]).await;
        script(format!(
            "release_asset(asset='{id}', note='three\\nred bars')"
        ));
        let result = turn(&current, vec![]).await;
        assert!(result.error.is_none(), "{:?}", result.error);
        {
            let state = current.state.lock().await;
            let names = |definitions: Vec<crate::tools::ToolDefinition>| {
                let names = definitions.into_iter().map(|d| d.name);
                names.collect::<Vec<_>>()
            };
            assert!(!names(state.definitions()).contains(&"release_asset".into()));
            assert!(names(state.available_definitions()).contains(&"release_asset".into()));
            // Nothing happens to what is not there.
            let before = state.history().len();
            for (asset, why) in [(id.as_str(), "no longer in"), ("x.png", "no asset 'x.png'")] {
                let args = json!({"asset":asset,"note":"n"});
                let error = state.release_asset(&args).unwrap_err();
                assert!(error.message.contains(why), "{}", error.message);
            }
            assert!(
                state
                    .release_asset(&json!({"asset":id,"note":" "}))
                    .is_err()
            );
            assert_eq!(state.history().len(), before);
        }
        turn(&current, vec![]).await;
        let session_id = current.id();
        current.shutdown().await.unwrap();
        drop(current);
        current = Session::resume(store(&root), &session_id, Default::default()).unwrap();
        turn(&current, vec![]).await;
        let sent = requests(&root);
        let note = format!("[image {id} released: three red bars]");
        assert_eq!(sent.len(), 5);
        assert!(sent[0].contains(&format!("[image e1.png is asset {id}]")));
        assert_eq!(
            sent.iter().map(|r| live(r)).collect::<Vec<_>>(),
            [1, 1, 0, 0, 0]
        );
        assert_eq!(
            sent.iter()
                .map(|r| r.matches(&note).count())
                .collect::<Vec<_>>(),
            // The call's result repeats it.
            [0, 0, 2, 2, 2]
        );
        assert_prefixes(&sent[..2]);
        assert_prefixes(&sent[2..]);
        // It can be read again, and released again.
        script(format!("open_asset(asset='{id}')"));
        turn(&current, vec![]).await;
        script(format!("read_image(attachment='{id}')"));
        turn(&current, vec![]).await;
        script(format!("release_asset(asset='{id}', note='still red')"));
        turn(&current, vec![]).await;
        let sent = requests(&root);
        assert_eq!(
            sent[5..].iter().map(|r| live(r)).collect::<Vec<_>>(),
            [0, 1, 1, 2, 2, 1]
        );
        assert!(sent[10].contains(&note) && sent[10].contains("released: still red]"));
        assert_prefixes(&sent[2..10]);
        // Also when compaction left nothing of it.
        let reason = "test".into();
        let event = HistoryEvent::HistoryReplace {
            history: vec![],
            reason,
        };
        current.control.commit("root", event).unwrap();
        script(format!("open_asset(asset='{id}')"));
        turn(&current, vec![]).await;
        assert_eq!(live(requests(&root).last().unwrap()), 1);
        current.shutdown().await.unwrap();
    }

    /// Its note reaches the next request even if its agent made none before a restart, or if
    /// the file left first.
    #[tokio::test]
    async fn a_release_survives_a_restart_and_an_earlier_drop() {
        for dropped in [false, true] {
            let (_temp, root) = workspace(1 << 40);
            let mut current = session(&root);
            let image = current
                .attach_bytes("a  b.png", "image/png", b"\x89PNG\r\n\x1a\n\0")
                .unwrap();
            turn(&current, vec![image.clone()]).await;
            {
                let state = current.state.lock().await;
                let args = json!({"asset":"a  b.png","note":"red"});
                state.release_asset(&args).unwrap();
                assert!(state.release_asset(&args).is_err());
            }
            if dropped {
                let placeholders = [(image.path.clone(), "[left]".to_owned())].into();
                let event = HistoryEvent::MediaShed { placeholders };
                current.control.commit("root", event).unwrap();
            }
            let id = current.id();
            current.shutdown().await.unwrap();
            drop(current);
            current = Session::resume(store(&root), &id, Default::default()).unwrap();
            turn(&current, vec![]).await;
            turn(&current, vec![]).await;
            let sent = requests(&root);
            let note = format!("[image {} released: red]", image.path);
            assert_eq!(
                sent.iter()
                    .map(|r| r.matches(&note).count())
                    .collect::<Vec<_>>(),
                [0, 1, 1]
            );
            assert_prefixes(&sent[1..]);
            current.shutdown().await.unwrap();
        }
    }

    #[tokio::test]
    async fn a_released_file_is_not_described() {
        let (_temp, root) = workspace(1 << 40);
        std::fs::write(root.join("describe"), "").unwrap();
        let current = session(&root);
        let mut png = b"\x89PNG\r\n\x1a\n".to_vec();
        png.resize(1_200_000, 0);
        let mut images = vec![];
        for n in 0..3 {
            let image = current.attach_bytes("shot.png", "image/png", &png).unwrap();
            turn(&current, vec![image.clone()]).await;
            if n == 0 {
                let args = json!({"asset":image.path,"note":"blank"});
                current.state.lock().await.release_asset(&args).unwrap();
            }
            images.push(image);
        }
        for image in &images[1..] {
            described(&current, image).await;
        }
        assert_eq!(describers(&current), ["mb/m", "mb/m"]);
        assert!(current.control.description(&images[0]).is_none());
        // A description joins the note.
        let args = json!({"asset":images[1].path,"note":"red"});
        let result = current.state.lock().await.release_asset(&args).unwrap();
        assert!(
            result.ends_with("released: red] [description: A red chart.]"),
            "{result}"
        );
        current.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn saved_files_are_private_and_capped() {
        use std::os::unix::fs::PermissionsExt;
        let (_temp, root) = workspace(1 << 40);
        let current = session(&root);
        let image = current
            .attach_bytes("a.png", "image/png", b"\x89PNG\r\n\x1a\n\0")
            .unwrap();
        let assets = current.control.journal.lock().unwrap().dir.join("assets");
        let mode = std::fs::metadata(assets.join(&image.path)).unwrap();
        assert_eq!(mode.permissions().mode() & 0o777, 0o600);
        for n in 0..52 {
            let big = std::fs::File::create(assets.join(format!("big{n}"))).unwrap();
            big.set_len(20 << 20).unwrap();
        }
        let error = current
            .attach_bytes("b.png", "image/png", b"\x89PNG\r\n\x1a\n\0")
            .unwrap_err();
        assert!(error.message.contains("1 GiB"), "{}", error.message);
        current.shutdown().await.unwrap();
    }

    /// A session fork repeats the conversation, so it keeps the cache alive.
    #[tokio::test]
    async fn a_session_fork_keeps_the_cache_alive() {
        let (_temp, root) = workspace(1 << 40);
        configure_provider(&root, json!({"cacheTtlSecs":300}));
        let current = session(&root);
        let mut png = b"\x89PNG\r\n\x1a\n".to_vec();
        png.resize(1_200_000, 0);
        for _ in 0..2 {
            let image = current.attach_bytes("shot.png", "image/png", &png).unwrap();
            turn(&current, vec![image]).await;
        }
        current
            .control
            .journal
            .lock()
            .unwrap()
            .backdate_use_for_test(std::time::Duration::from_secs(600));
        let expired = |session: &Session| {
            let journal = session.control.journal.lock().unwrap();
            journal.idle_for("root", 300)
        };
        assert!(expired(&current));
        let id = current.id();
        let fork = Session::fork(store(&root), &id, None, Default::default()).unwrap();
        turn(&fork, vec![]).await;
        assert!(!expired(&current));
        fork.shutdown().await.unwrap();
        current.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn compaction_leaves_all_images_out() {
        let (_temp, root) = workspace(1_000);
        images(&root, 2);
        let current = session(&root);
        let result = turn(&current, vec![]).await;
        assert!(result.error.is_none(), "{:?}", result.error);
        assert_eq!(result.stop, "end_turn");
        assert!(result.retries.iter().any(|r| r.ends_with("compacting")));
        assert_eq!(std::fs::read_to_string(root.join("compacted")).unwrap(), "");
        let sent = requests(&root);
        assert!(sent.iter().any(|r| r.contains("TRANSCRIPT DATA")));
        assert!(sent.iter().any(|r| r.contains("[Image e1.png (")));
        let messages: Value = serde_json::from_str(sent.last().unwrap()).unwrap();
        for message in messages.as_array().unwrap() {
            assert!(message["attachments"].as_array().is_none_or(Vec::is_empty));
            assert!(message["media"].as_array().is_none_or(Vec::is_empty));
        }
        current.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn compaction_respects_the_byte_cap_of_a_rejected_request() {
        let (_temp, root) = workspace(1 << 40);
        std::fs::write(root.join("text"), "75000").unwrap();
        let current = session(&root);
        // Fits the tail that compaction keeps by tokens, not by bytes.
        let result = say(&current, &"word ".repeat(12_000), vec![]).await;
        assert!(result.error.is_none(), "{:?}", result.error);
        let result = say(&current, &"more ".repeat(4_000), vec![]).await;
        assert!(result.error.is_none(), "{:?}", result.error);
        assert!(
            result.retries[0].ends_with("compacting"),
            "{:?}",
            result.retries
        );
        assert!(!requests(&root).last().unwrap().contains("word word"));
        current.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn a_compacted_request_above_the_byte_cap_is_shortened() {
        let (_temp, root) = workspace(1 << 40);
        std::fs::write(root.join("text"), "75000").unwrap();
        std::fs::write(root.join("long"), "").unwrap();
        let current = session(&root);
        let result = say(&current, &"word ".repeat(8_000), vec![]).await;
        assert!(result.error.is_none(), "{:?}", result.error);
        let result = say(&current, &"more ".repeat(10_000), vec![]).await;
        assert!(result.error.is_none(), "{:?}", result.error);
        let sent = requests(&root);
        let short = sent
            .iter()
            .filter(|r| r.contains("Keep the whole handoff under"));
        assert_eq!(short.count(), 1);
        assert!(!sent.last().unwrap().contains("PADDING"));
        current.shutdown().await.unwrap();
    }

    /// The bound leaves room for everything else that is sent, whatever the journal keeps
    /// beside it, and is halved for a handoff that overstepped it.
    #[tokio::test]
    async fn a_handoff_near_its_bound_fits() {
        let (_temp, root) = workspace(1 << 40);
        std::fs::write(root.join("text"), "75000").unwrap();
        std::fs::write(root.join("long"), "").unwrap();
        std::fs::write(root.join("fill"), "").unwrap();
        let current = session(&root);
        for n in 0..300 {
            let call = ToolCall {
                id: format!("meta{n}"),
                name: "read".into(),
                arguments: json!({"padding": "x".repeat(50)}),
                complete: true,
            };
            let event = HistoryEvent::ToolCall { call };
            current.control.commit("root", event).unwrap();
        }
        let result = say(&current, &"word ".repeat(8_000), vec![]).await;
        assert!(result.error.is_none(), "{:?}", result.error);
        // Keep room for the handoff after retaining the newest turn and tool schemas.
        let result = say(&current, &"more ".repeat(9_500), vec![]).await;
        assert!(result.error.is_none(), "{:?}", result.error);
        let sent = requests(&root);
        let bound = |r: &String| -> Option<usize> {
            let rest = r.split("Keep the whole handoff under ").nth(1)?;
            rest.split(' ').next()?.parse().ok()
        };
        let bounds: Vec<_> = sent.iter().filter_map(bound).collect();
        assert_eq!(bounds.len(), 1, "{bounds:?}");
        let limit = current.control.request_limits.get("mb/m");
        let last = current
            .control
            .journal
            .lock()
            .unwrap()
            .checkpoint("root")
            .unwrap()
            .request
            .body
            .len();
        assert!(last as u64 <= limit, "{last} > {limit}");
        assert!(bounds[0] > 1000, "{bounds:?}");
        current.shutdown().await.unwrap();
    }

    /// The first rejection can be far above the cap; rejected drafts come closer to it.
    #[tokio::test]
    async fn rejected_drafts_lower_the_limit_of_the_assembled_request() {
        let (_temp, root) = workspace(1 << 40);
        std::fs::write(root.join("text"), "100000").unwrap();
        let current = session(&root);
        let mut state = current.state.lock().await;
        let model = state.model().unwrap();
        let history = [HistoryEvent::User {
            text: "word ".repeat(30_000),
            attachments: vec![],
        }];
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let cancel = Default::default();
        crate::compaction::draft(&mut state, &model, &history, None, &tx, &cancel)
            .await
            .unwrap();
        let limit = current.control.request_limits.get("mb/m");
        assert!((75_000..150_000).contains(&limit), "{limit}");
        drop(state);
        current.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn a_request_that_cannot_fit_says_why() {
        let (_temp, root) = workspace(0);
        let current = session(&root);
        let error = turn(&current, vec![]).await.error.unwrap();
        assert_eq!(error.kind, ErrorKind::ContextOverflow);
        assert!(
            error.message.contains("request too large (HTTP 413)"),
            "{}",
            error.message
        );
        assert!(error.message.contains("Use /compact"), "{}", error.message);
        // The request, its repeat after compaction, and the compaction.
        assert_eq!(requests(&root).len(), 3);
        current.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn a_text_command_that_reports_413_on_stderr_recovers() {
        let (_temp, root) = workspace(0);
        let script = r#"cat > /dev/null; cd "$0"; if grep -q "TRANSCRIPT DATA" "$1"; then printf 'Objective: o\nDecisions and constraints: d\nCompleted work and evidence: c\nFiles and important facts: f\nUnfinished work and next steps: u\n'
elif [ -e rejected ]; then echo done; else touch rejected; echo "HTTP 413" >&2; exit 1; fi"#;
        std::fs::write(
            root.join("config/providers/mb.json"),
            json!({"type":"command","command":{"argv":["sh","-c",script,&root,"{messagesFile}"],"output":"text"},
                "models":{"m":{"capabilities":{"input":["text"],"output":["text"]}}}})
            .to_string(),
        )
        .unwrap();
        let current = session(&root);
        let result = turn(&current, vec![]).await;
        assert!(result.error.is_none(), "{:?}", result.error);
        assert!(
            result.retries[0].ends_with("compacting"),
            "{:?}",
            result.retries
        );
        current.shutdown().await.unwrap();
    }

    #[test]
    fn only_assets_without_a_kept_occurrence_are_dropped() {
        let item = |path: &str, seen| Item {
            attachment: Attachment {
                path: path.into(),
                name: path.into(),
                mime_type: "image/png".into(),
                placeholder: None,
            },
            event: 0,
            age: 0,
            bytes: 10,
            seen,
        };
        // "a" was sent again with the newest message.
        let items = [item("a", true), item("b", true), item("a", false)];
        let dropped: Vec<_> = excess(&items, 1, 10, true)
            .iter()
            .map(|i| i.attachment.path.as_str())
            .collect();
        assert_eq!(dropped, ["b"]);
    }

    #[tokio::test]
    async fn the_media_budget_leaves_room_for_the_rest_of_the_request() {
        let (_temp, root) = workspace(1 << 40);
        let current = session(&root);
        let state = current.state.lock().await;
        let model = state.model().unwrap();
        let mut request = state.prepare(&model, &[], &[]).unwrap();
        let mib = 1024 * 1024;
        for (text, rejected, expected) in [
            (0, None, 4 * mib),
            (3 * mib, None, 2 * mib),
            (8 * mib, None, MIN_BUDGET),
            (mib, Some(3 * mib), 2 * mib),
        ] {
            request.body = vec![b' '; text as usize];
            if let Some(limit) = rejected {
                let limits = &state.control.request_limits;
                limits.rejected("mb/m", limit / 3 * 4, &limits.revision("mb/m"));
            }
            // The wrapper adds a command provider's media to the body.
            assert_eq!(state.control.media_budget(&model, &request, mib), expected);
        }
        drop(state);
        current.shutdown().await.unwrap();
    }

    #[test]
    fn every_wire_sends_the_placeholder_instead_of_the_bytes() {
        let assets = tempfile::tempdir().unwrap();
        std::fs::write(assets.path().join("a.png"), b"\x89PNG\r\n\x1a\nbytes").unwrap();
        let attachment = Attachment {
            path: "a.png".into(),
            name: "a.png".into(),
            mime_type: "image/png".into(),
            placeholder: None,
        };
        let mut history = vec![
            HistoryEvent::User {
                text: "look".into(),
                attachments: vec![attachment.clone()],
            },
            HistoryEvent::ToolResult {
                id: "call_1".into(),
                name: "read_image".into(),
                output: "ok".into(),
                is_error: false,
                details: ToolResultDetails {
                    media: vec![MediaInput::Attachment { attachment }],
                    ..Default::default()
                },
            },
        ];
        let shed = HistoryEvent::MediaShed {
            placeholders: [("a.png".to_owned(), "[gone]".to_owned())].into(),
        };
        let data = {
            use base64::Engine as _;
            base64::engine::general_purpose::STANDARD.encode(b"\x89PNG\r\n\x1a\nbytes")
        };
        for expected in [false, true] {
            if expected {
                // As live and as replayed from the journal.
                let shed: HistoryEvent =
                    serde_json::from_value(serde_json::to_value(&shed).unwrap()).unwrap();
                reduce(&mut history, &shed);
                reduce(&mut history, &shed);
            }
            for wire in ["anthropic", "openai-chat", "openai-responses", "command"] {
                let model = model::history::tests::model(wire, false);
                let mut model = model;
                model.config.capabilities.input.push(Modality::Image);
                let request = model
                    .prepare_with_assets("s", &[], &history, "s", Some(assets.path().into()))
                    .unwrap();
                // Two images count as tokens on every wire.
                assert_eq!(request.input_estimate >= 8192, !expected, "{wire}");
                let body = String::from_utf8(request.body).unwrap();
                assert_eq!(
                    body.matches("[gone]").count(),
                    2 * usize::from(expected),
                    "{wire}"
                );
                if wire != "command" {
                    assert_eq!(body.contains(&data), !expected, "{wire}");
                }
                assert_eq!(body.contains("a.png"), !expected, "{wire}");
            }
        }
    }
}
