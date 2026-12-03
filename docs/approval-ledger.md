# The approval ledger

In the `auto` and `unattended` permission modes a safety model reviews the agent's actions. To judge an action the way you would, every review sees the **approval ledger**: short rules about what you allowed the agent to do (permissions) and what you forbade, limited or set conditions on (restrictions). Rules come only from messages you typed yourself. Pastes, attached files, tool output, other agents' messages and Cockpit Code's own notices never add one.

## Where rules come from

After each message you send, two small calls to the safety model run next to the agent:

1. The **writer** reads only the words you typed (framed content such as a paste is replaced by `[not typed by the user]`) and the current rules, and proposes changes: add a rule, update one, or remove one.
2. Cockpit Code sorts every proposal by its effect. Adding a restriction and removing a permission only allow less, so they are applied as they are. Everything else (a new permission, a removed restriction, any change of a rule's wording, any rule you want kept beyond this session) is less safe.
3. The **verifier** checks each less-safe change against your words: are they exactly what you said, and nothing broader? It also checks **coverage**: does the ledger keep every restriction and every condition you set, at least as broadly as you said it? Cockpit Code drops a change the verifier does not accept. If the verifier finds a gap, times out or answers in a way Cockpit Code cannot read, your typed message is kept word for word as a session restriction ("your words, kept whole"), so nothing you ruled out is lost.

Your words are also kept whole when a change is dropped or waits for your confirmation, or when the rules changed while the message was being checked, since the ledger the verifier judged is then not the one in force. A review waits for both calls on your earlier messages, as long as its deadline allows. With a provider that limits concurrent calls (`maxConcurrentContexts`), the two calls run only when a review needs them, so a confirmation request shows up when the agent next does something that is reviewed. If the writer cannot read a message after a retry, Cockpit Code keeps the message word for word as a restriction and ends the session permissions from before it, because the message may have withdrawn them.

## Three levels

| Level | Holds for | Kept in |
|---|---|---|
| Session | this session only (a permission only for the agent you said it to, or for every agent if you said it to the root agent) | the session's journal |
| Project | every session in this repository (the git top level of the session directory, or the directory itself outside git) | `<data>/approval-ledger/projects/<sha256 of the project path>.json` |
| Global | every session anywhere | `<data>/approval-ledger/global.json` |

`<data>` is Cockpit Code's data directory: `cockpit-code doctor` prints it (`DATA=`). Project and global rules are never written inside the project, so nothing can be committed by accident, and only Cockpit Code writes these files. An agent's `write` or `edit` of anything in the data directory asks you in every mode, safety reviews treat any other change there as unsafe, and Cockpit Code records a digest of each file it writes (`<data>/approval-ledger/pins.json`): a file changed or removed any other way counts as unreadable (see below). If the data directory lies inside the project (for example when you start a session in your home directory and it is not a git repository), no project or global rule can be kept from that session, and of the rules already there only restrictions are used, because a permission there could have come from the project.

Rules apply at the session level unless you ask for them to last: say "always", "in this repo", "from now on" or "every session". Then Cockpit Code asks you to confirm (see below). A one-time permission ("push this once", "go ahead now") is always a session rule that one action can use, until you write to that agent again.

When rules contradict each other, the newer one wins within a level, and the narrower level wins across levels (session over project, project over global), with one exception: a permission never overrides a project or global restriction unless you confirmed lifting it for the session (see below).

## Confirmations

Cockpit Code asks you before:

- **keeping a rule for the project or everywhere.** Until you approve it, the rule holds for this session only. If you approve, it is stored at that level and the session copy ends. If you decline, it stays a session rule. A stored rule never lifts a restriction: if it contradicts one of another level, the request says that the restriction stays in force; one that contradicts a restriction at the level it would be kept at is not offered (lift that restriction for the session, or remove it first).
- **lifting a project or global restriction for this session.** When a new session permission contradicts a standing restriction, the permission does nothing until you approve. The request shows the restriction (its level, its wording and the words you typed when you set it) next to what you just typed. If you approve, the permission applies for this session only, and the restriction stays in place for other sessions. If you decline, the restriction keeps holding and the permission ends.
- **changing or removing a project or global restriction, or changing a stored permission.** Nothing changes until you approve. Removing a stored permission needs no confirmation, since it only allows less.

If the level holds a restriction that a request to keep or change a permission was never checked against (one kept meanwhile, for example from another session), approving it fails and asks you to say it again, so it is checked. Likewise, when the rules change while a message is being checked, nothing that would allow more is taken from it, and its words are kept whole.

In the terminal UI the request appears as a dialog (`/answer` reopens one you put off). ACP clients get a `session/request_permission` request with `_meta.cockpit-code.ledgerRequest`. In headless mode (`cockpit-code -p`) and in the `unattended` mode nobody can confirm, so every request is declined: rules stay at the session level, and standing restrictions keep holding.

A project may hold at most 100 permissions, and so may the global ledger. Revoke one before you keep another. Restrictions have no count limit. If all of them together become too long for a review, reviews fail until you revoke some.

## Seeing and revoking rules

- **Terminal UI:** `/ledger` lists the rules of every level with where each came from, shows where the project and global files are, and revokes the selected rule with `r` (`e` also shows the rules that ended).
- **ACP:** `/ledger` (or `/ledger list`) answers with the rules and the open requests, also as `_meta.cockpit-code.approvalLedger`. `/ledger revoke <id>` revokes a rule.

Revoking needs no confirmation and takes effect from the next review, in every session: the message a revoked rule came from no longer counts as permission anywhere a review shows it, a session's copy of a kept rule ends with it, and no review can read that message's words through another rule kept from it any more (you still see them in confirmation requests). To bring a rule back, say it again.

## When a file cannot be read

If a project or global file cannot be read (it is corrupt, not a regular file, a symbolic link, written by a newer version, or changed or removed outside Cockpit Code), or the ledger's directories are links, Cockpit Code uses nothing from it and never overwrites it. You see an error, and every safety review fails until you fix it: put back the file as Cockpit Code wrote it, or, to start that level afresh, remove the file together with its line in `pins.json`. Cockpit Code writes these files whole, under a lock, so sessions running at the same time see each other's changes at their next review.

## Older sessions

Sessions from before these levels existed keep their ledger: each entry, a passage of your message word for word, shows as a session rule with the passage as its wording.
