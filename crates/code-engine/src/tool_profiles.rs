//! Advertisement is independent of availability. Filter capabilities first.
use crate::{
    context::Surface,
    schema::EngineError,
    tool_names::{self, Names, Overrides},
    tools::{ToolBox, ToolDefinition},
};
use code_config::tools::Profile;
use std::collections::BTreeMap;

pub(crate) fn selected(profiles: &BTreeMap<String, Profile>, model: &str) -> Profile {
    profiles
        .get(model)
        .or_else(|| {
            model
                .split_once('/')
                .and_then(|(p, _)| profiles.get(&format!("{p}/")))
        })
        .or_else(|| profiles.get(""))
        .copied()
        .unwrap_or_default()
}
/// Every tool one agent may be given, before model capabilities and overrides.
pub(crate) struct Available {
    pub lsp: bool,
    pub terminal: bool,
    pub generate: bool,
    pub web_search: bool,
    pub remaining_depth: Option<usize>,
    pub child: bool,
}
impl Available {
    pub fn definitions(&self) -> Vec<ToolDefinition> {
        let mut definitions = ToolBox::definitions();
        definitions.retain(|d| d.name != "lsp" || self.lsp);
        definitions.retain(|d| !d.is_user_action() || self.terminal);
        definitions.push(crate::script::definition());
        definitions.extend(crate::session_tools::definitions());
        definitions.extend(crate::tools::web::definitions());
        definitions.retain(|d| d.name != "web_search" || self.web_search);
        if self.generate {
            definitions.push(crate::tools::generate::definition());
        }
        definitions.extend(crate::tree::definitions(self.remaining_depth, self.child));
        add_hints(&mut definitions);
        definitions
    }
}
/// Native tools and callable catalog from an agent's capability-filtered tools.
/// `flat_child`: in a flat session, whether the agent is a child.
pub(crate) fn surface(
    raw: Vec<ToolDefinition>,
    overrides: &Overrides,
    profile: Profile,
    flat_child: Option<bool>,
) -> Result<Surface, EngineError> {
    let names = tool_names::names(overrides);
    let mut catalog = tool_names::apply(raw, overrides)?;
    if let Some(child) = flat_child {
        crate::flat::filter_tools(&mut catalog, child, &names);
    }
    Ok((native(&catalog, profile, &names), catalog))
}
/// `catalog` already excludes disabled, unsupported and role-forbidden tools.
/// Extensions remain in that catalog; this function only selects native advertising.
pub(crate) fn native(
    catalog: &[ToolDefinition],
    profile: Profile,
    names: &Names,
) -> Vec<ToolDefinition> {
    catalog
        .iter()
        .filter(|tool| {
            !matches!(
                names.canonical(&tool.name),
                "graph" | "context_pack" | "change_impact" | "open_asset" | "release_asset"
            ) && (profile == Profile::Full
                || matches!(
                    names.canonical(&tool.name),
                    "read"
                        | "write"
                        | "edit"
                        | "shell"
                        | "grep"
                        | "glob"
                        | "code"
                        | "script"
                        | "history"
                        | "question"
                        | "terminal"
                        | "user_script"
                        | "user_queue"
                        | "heartbeat"
                        | "answer"
                        | "escalate"
                        | "message"
                        | "task"
                        | "agents"
                        | "jobs"
                        | "scope"
                        | "criteria"
                        | "skill"
                        | "report"
                        | "compact"
                ))
        })
        .cloned()
        .map(|mut tool| {
            if let Some((description, _)) = tool.description.split_once("\nDiscovery: ") {
                tool.description = description.to_owned();
            }
            tool
        })
        .collect()
}
/// Hints become part of the frozen catalog; description overrides may replace them.
pub(crate) fn add_hints(definitions: &mut [ToolDefinition]) {
    for tool in definitions {
        let hint = match tool.name.as_str() {
            "code" => {
                "Need a definition or several outlines? Use native code symbol_find/outline; in script print only relevant names/ranges."
            }
            "graph" => {
                "Tracing several import/call edges? In script inspect tools.describe(name='graph'), then call graph(...); verify missing/ambiguous edges in source or available LSP."
            }
            "context_pack" => {
                "Need a bounded map of a known multi-file target? In script inspect tools.describe(name='context_pack'), then call context_pack(...); read relevant source afterward."
            }
            "change_impact" => {
                "Need downstream hints for a specified diff? In script inspect tools.describe(name='change_impact'), then call change_impact(base=...,target=...,path=...); use git diff for the patch."
            }
            "lsp" => {
                "Need semantic navigation with a detected server? In script inspect tools.describe(name='lsp'), then call lsp(...); fall back once if unavailable."
            }
            "web_search" => {
                "Need current external docs without a URL? In script inspect tools.describe(name='web_search'), then call web_search(...) and fetch a selected source."
            }
            "web_fetch" => {
                "Have a documentation/page URL? In script inspect tools.describe(name='web_fetch'), then call web_fetch(url=...); follow returned offsets."
            }
            "models" => {
                "Choosing an unfamiliar child model or fixing eligibility? In script inspect tools.describe(name='models'), then models.list/describe/rank(...); reuse known valid IDs."
            }
            "decide" => {
                "Making a consequential tradeoff worth preserving? In script inspect tools.describe(name='decide'), then decide(...); skip trivial or automatically recorded choices."
            }
            "decisions" => {
                "Root needs an earlier choice or rationale? In script inspect tools.describe(name='decisions'), then decisions.search/list(...)."
            }
            "history" => {
                "Need an earlier exchange or child answer? Use native history with relevant agent/context and bounded fields; Monty history.query/search/read also works."
            }
            "read_image" => {
                "If image-capable and the answer depends on pixels, use native read_image; for a media extension inspect tools.describe(name='read_image') in script."
            }
            _ => continue,
        };
        tool.description.push_str("\nDiscovery: ");
        tool.description.push_str(hint);
    }
}
