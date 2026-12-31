//! Credential stores: the one denylist of them, and the gate around Cockpit
//! Code's own wsmp credential files.
#[cfg(all(test, unix))]
mod path_tests;
mod paths;
mod search;
mod shell_vars;
use crate::{paths::Resolver, tools::PreparedOperation};
use brush_parser::ast::{self, Command, CommandPrefixOrSuffixItem, CompoundCommand};
pub(crate) use paths::{credential_operation, credential_operation_in_job};
use search::{SearchPath, recursive_program, search_roots};
use shell_vars::{
    ExpandedWord, MAX_AST_DEPTH, MAX_AST_STEPS, ParseOutcome, VarEnv, command_substitutions,
    expand_assignment_rhs, expand_word, is_reserved_env, is_valid_ident, loose_scan_words,
    parse_program_bounded,
};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

/// How certainly an operation reaches the wsmp credential files. `Clear`
/// means a literal, non-dynamic path inside them (or a Secret Service
/// program); `Possible` means the hit came only through an unknown or
/// dynamic working directory or a search root above the credentials
/// directory, so the safety sidecar judges it instead of a hard refusal.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum WsmpHit {
    Clear,
    Possible,
}

/// Whether the wsmp scan matches `op` at all (`clear_only` false) or by a
/// clear hit only (`clear_only` true).
fn scan_of(op: &PreparedOperation, data: &Path, clear_only: bool) -> bool {
    let resolver = Resolver::new(op.effective_cwd().to_owned());
    let configured = data.join("credentials");
    // Resolve existing ancestors too (notably /var -> /private/var on macOS).
    let resolved = resolver
        .resolve_literal(&configured.to_string_lossy())
        .unwrap_or_else(|_| configured.clone());
    let credentials = [configured, resolved];
    if matches!(op.call.name.as_str(), "read" | "grep" | "glob") {
        // A literal path inside the credentials directory is clear; a
        // search root above it (or any glob) is merely possible.
        let inside = |p: &Path| touches(p, &credentials, false);
        let wide = |p: &Path| touches(p, &credentials, true) && !clear_only;
        return op.target.as_deref().is_some_and(|p| inside(p) || wide(p))
            || op.named().is_some_and(|p| inside(&p) || wide(&p));
    }
    let command = match op.call.name.as_str() {
        "shell" => op.command.as_deref(),
        "jobs" if op.call.arguments["action"] == "input" => op.call.arguments["chars"].as_str(),
        _ => None,
    };
    let Some(command) = command else {
        return false;
    };
    let default_shell;
    let shell = if op.shell.is_empty() {
        default_shell = crate::tools::Shells::resolve().name(None);
        &default_shell
    } else {
        &op.shell
    };
    let scan = Scan {
        data,
        credentials: &credentials,
        jobs: op.call.name == "jobs",
        interactive: op.call.arguments["tty"] == true,
        clear_only,
    };
    let mut state = ExecState::new(op.effective_cwd().to_owned(), false);
    let mut steps = MAX_AST_STEPS;
    if scan.command(command, shell, &mut state, 0, &mut steps) {
        return true;
    }
    // An interactive shell whose working directory is inside the
    // credentials directory is a clear hit; a search root above it is
    // merely possible (mirrors the in-argv interactive check).
    op.call.name == "shell"
        && op.call.arguments["tty"] == true
        && touches(op.effective_cwd(), &credentials, true)
        && (!clear_only || touches(op.effective_cwd(), &credentials, false))
}

/// Token files must never be exposed by a cached verdict or session grant.
#[cfg(test)]
pub(super) fn requires_approval(op: &PreparedOperation, data: &Path) -> bool {
    scan_of(op, data, false)
}

/// How certainly `op` reaches the wsmp credential files: `Clear` for a
/// literal path inside them or a Secret Service program, `Possible` when
/// only an unknown or dynamic working directory or a search root above
/// the credentials directory dragged it in.
pub(super) fn hit(op: &PreparedOperation, data: &Path) -> Option<WsmpHit> {
    if !scan_of(op, data, false) {
        return None;
    }
    if scan_of(op, data, true) {
        Some(WsmpHit::Clear)
    } else {
        Some(WsmpHit::Possible)
    }
}

pub(super) fn requires_approval_in_job(
    op: &PreparedOperation,
    data: &Path,
    context: Option<(PathBuf, bool, bool)>,
) -> bool {
    hit_in_job(op, data, context).is_some()
}

pub(super) fn hit_in_job(
    op: &PreparedOperation,
    data: &Path,
    context: Option<(PathBuf, bool, bool)>,
) -> Option<WsmpHit> {
    let Some((cwd, unknown, interpreter)) = context else {
        return hit(op, data);
    };
    let mut op = op.clone();
    op.execution_cwd = Some(cwd.clone());
    let configured = data.join("credentials");
    let resolved = Resolver::new(cwd.clone())
        .resolve_literal(&configured.to_string_lossy())
        .unwrap_or_else(|_| configured.clone());
    let credentials = [configured, resolved];
    // The command scan with the job's tracked working directory and its
    // unknown flag, at the requested certainty.
    let scan = |clear_only: bool| {
        let scan = Scan {
            data,
            credentials: &credentials,
            jobs: true,
            interactive: false,
            clear_only,
        };
        let text = op.call.arguments["chars"].as_str().unwrap_or("");
        let mut state = ExecState::new(cwd.clone(), unknown);
        let mut steps = MAX_AST_STEPS;
        scan.command(text, "bash", &mut state, 0, &mut steps)
    };
    let script = |clear_only: bool| {
        interpreter && {
            let scan = Scan {
                data,
                credentials: &credentials,
                jobs: true,
                interactive: false,
                clear_only,
            };
            let text = op.call.arguments["chars"].as_str().unwrap_or("");
            let state = ExecState::new(cwd.clone(), unknown);
            scan.script(text, &state.cwd, state.unknown, &state.vars)
        }
    };
    if !scan(false) && !script(false) {
        return None;
    }
    Some(if scan(true) || script(true) {
        WsmpHit::Clear
    } else {
        WsmpHit::Possible
    })
}

#[derive(Clone)]
struct ExecState {
    cwd: PathBuf,
    unknown: bool,
    tentative_cwd: bool,
    vars: VarEnv,
    defined_functions: BTreeSet<String>,
    has_dynamic_function_def: bool,
}

impl ExecState {
    fn new(cwd: PathBuf, unknown: bool) -> Self {
        Self {
            cwd,
            unknown,
            tentative_cwd: false,
            vars: VarEnv::default(),
            defined_functions: BTreeSet::new(),
            has_dynamic_function_def: false,
        }
    }

    fn inherit_functions(&mut self, other: &Self) {
        self.defined_functions
            .extend(other.defined_functions.iter().cloned());
        self.has_dynamic_function_def |= other.has_dynamic_function_def;
    }
}

struct WalkCtx<'a> {
    shell: &'a str,
    raw: &'a str,
    steps: &'a mut usize,
    clear_only: bool,
}

impl WalkCtx<'_> {
    fn exhausted(&mut self, depth: usize) -> bool {
        if depth >= MAX_AST_DEPTH || *self.steps == 0 {
            return !self.clear_only;
        }
        *self.steps -= 1;
        false
    }
}

#[derive(Clone, Copy)]
struct Scan<'a> {
    data: &'a Path,
    credentials: &'a [PathBuf],
    jobs: bool,
    interactive: bool,
    /// Report only hits a literal, non-dynamic path or a Secret Service
    /// program produced: everything an unknown or dynamic working
    /// directory or a search root above the credentials directory could
    /// have dragged in is left out. `hit` runs the scan twice to tell a
    /// clear wsmp hit from a merely possible one.
    clear_only: bool,
}

impl Scan<'_> {
    fn command(
        &self,
        text: &str,
        shell: &str,
        state: &mut ExecState,
        depth: usize,
        steps: &mut usize,
    ) -> bool {
        let mut ctx = WalkCtx {
            shell,
            raw: text,
            steps,
            clear_only: self.clear_only,
        };
        if ctx.exhausted(depth) {
            return true;
        }
        let program = match parse_program_bounded(text, shell) {
            ParseOutcome::Parsed(program) => program,
            ParseOutcome::NestingExceeded => return !self.clear_only,
            ParseOutcome::Unparseable => {
                return !self.clear_only
                    && loose_scan_words(text).iter().any(|word| {
                        self.word_raw(word, &state.cwd, state.unknown, false, &state.vars)
                    });
            }
        };
        for complete in &program.complete_commands {
            if self.walk_compound_list(complete, state, true, depth + 1, &mut ctx) {
                return true;
            }
        }
        false
    }

    fn walk_compound_list(
        &self,
        list: &ast::CompoundList,
        state: &mut ExecState,
        top_level: bool,
        depth: usize,
        ctx: &mut WalkCtx<'_>,
    ) -> bool {
        if ctx.exhausted(depth) {
            return true;
        }
        for ast::CompoundListItem(and_or, sep) in &list.0 {
            if matches!(sep, ast::SeparatorOperator::Async) {
                let mut sub = state.clone();
                if self.walk_and_or_list(and_or, &mut sub, false, depth + 1, ctx) {
                    return true;
                }
            } else if self.walk_and_or_list(and_or, state, top_level, depth + 1, ctx) {
                return true;
            }
        }
        false
    }

    fn walk_and_or_list(
        &self,
        list: &ast::AndOrList,
        state: &mut ExecState,
        top_level: bool,
        depth: usize,
        ctx: &mut WalkCtx<'_>,
    ) -> bool {
        if ctx.exhausted(depth) {
            return true;
        }
        let mut last_confirmed_cwd = state.cwd.clone();
        let pre_tentative = state.tentative_cwd;
        state.tentative_cwd = false;
        if self.walk_pipeline(&list.first, state, top_level, depth + 1, ctx) {
            return true;
        }
        if !state.tentative_cwd {
            last_confirmed_cwd = state.cwd.clone();
        }
        for item in &list.additional {
            match item {
                ast::AndOr::And(pipeline) => {
                    let prev_cwd = state.cwd.clone();
                    if self.walk_pipeline(pipeline, state, false, depth + 1, ctx) {
                        return true;
                    }
                    if !state.tentative_cwd && state.cwd != prev_cwd {
                        last_confirmed_cwd = state.cwd.clone();
                        state.unknown = true;
                    } else if state.cwd != prev_cwd {
                        state.unknown = true;
                    }
                }
                ast::AndOr::Or(pipeline) => {
                    // `||` runs if the preceding command failed (including a failed `cd`).
                    if state.tentative_cwd {
                        state.cwd = last_confirmed_cwd.clone();
                        state.unknown = true;
                        state.tentative_cwd = false;
                    }
                    let prev_cwd = state.cwd.clone();
                    if self.walk_pipeline(pipeline, state, false, depth + 1, ctx) {
                        return true;
                    }
                    if state.cwd != prev_cwd {
                        state.unknown = true;
                    }
                }
            }
        }
        // After `;` / newline, a `cd` to a non-existent dir may have failed,
        // leaving the shell in `last_confirmed_cwd`.
        if state.tentative_cwd {
            state.cwd = last_confirmed_cwd;
            state.unknown = true;
            state.tentative_cwd = false;
        } else {
            state.tentative_cwd = pre_tentative;
        }
        false
    }

    fn walk_pipeline(
        &self,
        pipeline: &ast::Pipeline,
        state: &mut ExecState,
        top_level: bool,
        depth: usize,
        ctx: &mut WalkCtx<'_>,
    ) -> bool {
        if ctx.exhausted(depth) {
            return true;
        }
        if pipeline.seq.len() == 1 {
            return self.walk_command(&pipeline.seq[0], state, top_level, depth + 1, ctx);
        }
        for (idx, cmd) in pipeline.seq.iter().enumerate() {
            let mut stage = state.clone();
            if self.walk_command(cmd, &mut stage, false, depth + 1, ctx) {
                return true;
            }
            if idx + 1 == pipeline.seq.len() {
                state.vars.taint_diff(&stage.vars);
                state.inherit_functions(&stage);
                if stage.cwd != state.cwd || stage.unknown {
                    state.unknown = true;
                }
            }
        }
        false
    }

    fn walk_command(
        &self,
        command: &Command,
        state: &mut ExecState,
        top_level: bool,
        depth: usize,
        ctx: &mut WalkCtx<'_>,
    ) -> bool {
        if ctx.exhausted(depth) {
            return true;
        }
        match command {
            Command::Simple(sc) => self.walk_simple(sc, state, top_level, depth + 1, ctx),
            Command::Compound(cc, redirects) => {
                if let Some(list) = redirects
                    && self.walk_redirects(&list.0, state, depth + 1, ctx)
                {
                    return true;
                }
                self.walk_compound_command(cc, state, depth + 1, ctx)
            }
            Command::Function(f) => {
                // Rule A: record function name, clear bindings, mark cwd unknown, inspect body.
                let fname = expand_word(&f.fname.value, &state.vars);
                if fname.dynamic {
                    state.has_dynamic_function_def = true;
                } else {
                    state.defined_functions.insert(fname.text);
                }
                state.vars.clear_all();
                state.unknown = true;
                let mut body_state = state.clone();
                if let Some(list) = &f.body.1
                    && self.walk_redirects(&list.0, &body_state, depth + 1, ctx)
                {
                    return true;
                }
                self.walk_compound_command(&f.body.0, &mut body_state, depth + 1, ctx)
            }
        }
    }

    fn walk_compound_command(
        &self,
        compound: &CompoundCommand,
        state: &mut ExecState,
        depth: usize,
        ctx: &mut WalkCtx<'_>,
    ) -> bool {
        if ctx.exhausted(depth) {
            return true;
        }
        // Rule A: any compound construct runs with `top_level = false` and clears
        // static bindings so ambiguous mutations always fail closed.
        let mut cwd_changed = false;
        let hit = match compound {
            CompoundCommand::Subshell(s) => {
                let mut sub = state.clone();
                self.walk_compound_list(&s.list, &mut sub, false, depth + 1, ctx)
            }
            CompoundCommand::BraceGroup(b) => {
                self.walk_compound_list(&b.list, state, false, depth + 1, ctx)
            }
            CompoundCommand::IfClause(i) => {
                let mut sub = state.clone();
                if self.walk_compound_list(&i.condition, &mut sub, false, depth + 1, ctx)
                    || self.walk_compound_list(&i.then, &mut sub, false, depth + 1, ctx)
                {
                    return true;
                }
                cwd_changed |= sub.cwd != state.cwd || sub.unknown;
                state.inherit_functions(&sub);
                for else_clause in i.elses.iter().flatten() {
                    let mut branch = state.clone();
                    if let Some(cond) = &else_clause.condition
                        && self.walk_compound_list(cond, &mut branch, false, depth + 1, ctx)
                    {
                        return true;
                    }
                    if self.walk_compound_list(
                        &else_clause.body,
                        &mut branch,
                        false,
                        depth + 1,
                        ctx,
                    ) {
                        return true;
                    }
                    cwd_changed |= branch.cwd != state.cwd || branch.unknown;
                    state.inherit_functions(&branch);
                }
                false
            }
            CompoundCommand::CaseClause(c) => {
                if self.walk_word_substitutions(&c.value.value, false, state, depth + 1, ctx) {
                    return true;
                }
                for item in &c.cases {
                    for pat in &item.patterns {
                        if self.walk_word_substitutions(&pat.value, false, state, depth + 1, ctx) {
                            return true;
                        }
                    }
                    if let Some(body) = &item.cmd {
                        let mut branch = state.clone();
                        if self.walk_compound_list(body, &mut branch, false, depth + 1, ctx) {
                            return true;
                        }
                        cwd_changed |= branch.cwd != state.cwd || branch.unknown;
                        state.inherit_functions(&branch);
                    }
                }
                false
            }
            CompoundCommand::ForClause(f) => {
                if is_reserved_env(&f.variable_name) {
                    state.unknown = true;
                }
                for w in f.values.iter().flatten() {
                    if self.walk_word_substitutions(&w.value, false, state, depth + 1, ctx) {
                        return true;
                    }
                    let exp = expand_word(&w.value, &state.vars);
                    if self.touches_data_or_credentials(&exp, &state.cwd) {
                        return true;
                    }
                }
                state.vars.clear_all();
                let mut sub = state.clone();
                if self.walk_compound_list(&f.body.list, &mut sub, false, depth + 1, ctx) {
                    return true;
                }
                state.inherit_functions(&sub);
                cwd_changed |= sub.cwd != state.cwd || sub.unknown;
                if cwd_changed {
                    sub.unknown = true;
                    if self.walk_compound_list(&f.body.list, &mut sub, false, depth + 1, ctx) {
                        return true;
                    }
                }
                false
            }
            CompoundCommand::WhileClause(w) | CompoundCommand::UntilClause(w) => {
                state.vars.clear_all();
                let mut sub = state.clone();
                if self.walk_compound_list(&w.0, &mut sub, false, depth + 1, ctx)
                    || self.walk_compound_list(&w.1.list, &mut sub, false, depth + 1, ctx)
                {
                    return true;
                }
                state.inherit_functions(&sub);
                cwd_changed |= sub.cwd != state.cwd || sub.unknown;
                if cwd_changed {
                    sub.unknown = true;
                    if self.walk_compound_list(&w.0, &mut sub, false, depth + 1, ctx)
                        || self.walk_compound_list(&w.1.list, &mut sub, false, depth + 1, ctx)
                    {
                        return true;
                    }
                }
                false
            }
            CompoundCommand::Arithmetic(a) => {
                self.walk_word_substitutions(&a.expr.value, false, state, depth + 1, ctx)
            }
            CompoundCommand::ArithmeticForClause(a) => {
                for expr in [&a.initializer, &a.condition, &a.updater]
                    .into_iter()
                    .flatten()
                {
                    if self.walk_word_substitutions(&expr.value, false, state, depth + 1, ctx) {
                        return true;
                    }
                }
                state.vars.clear_all();
                let mut sub = state.clone();
                if self.walk_compound_list(&a.body.list, &mut sub, false, depth + 1, ctx) {
                    return true;
                }
                state.inherit_functions(&sub);
                cwd_changed |= sub.cwd != state.cwd || sub.unknown;
                if cwd_changed {
                    sub.unknown = true;
                    if self.walk_compound_list(&a.body.list, &mut sub, false, depth + 1, ctx) {
                        return true;
                    }
                }
                false
            }
            CompoundCommand::Coprocess(c) => {
                let mut sub = state.clone();
                self.walk_command(&c.body, &mut sub, false, depth + 1, ctx)
            }
            CompoundCommand::ExtendedTest(e) => {
                self.walk_word_substitutions(&e.to_string(), false, state, depth + 1, ctx)
            }
        };
        state.vars.clear_all();
        if cwd_changed {
            state.unknown = true;
        }
        hit
    }

    fn walk_simple(
        &self,
        sc: &ast::SimpleCommand,
        state: &mut ExecState,
        top_level: bool,
        depth: usize,
        ctx: &mut WalkCtx<'_>,
    ) -> bool {
        if ctx.exhausted(depth) {
            return true;
        }
        let mut had_prefix_assign = false;
        if let Some(prefix) = &sc.prefix {
            for item in &prefix.0 {
                match item {
                    CommandPrefixOrSuffixItem::IoRedirect(r) => {
                        if self.walk_redirect(r, state, depth + 1, ctx) {
                            return true;
                        }
                    }
                    CommandPrefixOrSuffixItem::AssignmentWord(a, w) => {
                        if self.walk_word_substitutions(&w.value, false, state, depth + 1, ctx) {
                            return true;
                        }
                        if self.inspect_and_bind_assignment(
                            a,
                            state,
                            top_level && sc.word_or_name.is_none(),
                        ) {
                            return true;
                        }
                        if sc.word_or_name.is_some() {
                            had_prefix_assign = true;
                        }
                    }
                    _ => {}
                }
            }
        }

        let Some(name_word) = &sc.word_or_name else {
            if let Some(suffix) = &sc.suffix {
                for item in &suffix.0 {
                    if let CommandPrefixOrSuffixItem::IoRedirect(r) = item
                        && self.walk_redirect(r, state, depth + 1, ctx)
                    {
                        return true;
                    }
                }
            }
            return false;
        };

        if self.walk_word_substitutions(&name_word.value, false, state, depth + 1, ctx) {
            return true;
        }
        let mut suffix_items: Vec<(&str, Option<&ast::Assignment>)> = Vec::new();
        if let Some(suffix) = &sc.suffix {
            for item in &suffix.0 {
                match item {
                    CommandPrefixOrSuffixItem::Word(w) => {
                        if self.walk_word_substitutions(&w.value, false, state, depth + 1, ctx) {
                            return true;
                        }
                        suffix_items.push((&w.value, None));
                    }
                    CommandPrefixOrSuffixItem::AssignmentWord(a, w) => {
                        if self.walk_word_substitutions(&w.value, false, state, depth + 1, ctx) {
                            return true;
                        }
                        suffix_items.push((&w.value, Some(a)));
                    }
                    CommandPrefixOrSuffixItem::IoRedirect(r) => {
                        if self.walk_redirect(r, state, depth + 1, ctx) {
                            return true;
                        }
                    }
                    CommandPrefixOrSuffixItem::ProcessSubstitution(_, sub) => {
                        let mut sub_state = state.clone();
                        if self.walk_compound_list(&sub.list, &mut sub_state, false, depth + 1, ctx)
                        {
                            return true;
                        }
                    }
                }
            }
        }

        let prog_word = expand_word(&name_word.value, &state.vars);
        if prog_word.has_side_effect_assign {
            state.vars.clear_all();
        }
        let mut expanded_args = Vec::with_capacity(suffix_items.len());
        for (raw, _) in &suffix_items {
            let exp = expand_word(raw, &state.vars);
            if exp.has_side_effect_assign {
                state.vars.clear_all();
            }
            expanded_args.push(exp);
        }

        let Some((program, args, directory)) = execution(
            &prog_word.text,
            &expanded_args,
            state.cwd.clone(),
            |word, dir| self.word_expanded(word, dir, state.unknown, false),
            |text, dir| {
                self.word_text(text, dir, state.unknown, false)
                    || self.touches_data_or_credentials(&expand_word(text, &state.vars), dir)
            },
        ) else {
            return true;
        };
        let mut local_cwd = directory;
        let mut local_unknown = state.unknown;
        if self.argv(
            program,
            args,
            &mut local_cwd,
            &mut local_unknown,
            &mut state.vars,
            &mut state.defined_functions,
            &mut state.has_dynamic_function_def,
            depth,
            ctx,
        ) {
            return true;
        }

        // Parent-shell state updates (cd, export, mutating builtins).
        let (parent_prog, parent_offset) = parent_program(&prog_word.text, &expanded_args);
        let parent_args = &expanded_args[parent_offset..];
        let parent_suffix = &suffix_items[parent_offset..];

        if had_prefix_assign {
            state.vars.clear_all();
        }
        if !matches!(basename(&prog_word.text), "command" | "builtin")
            && (state.has_dynamic_function_def || state.defined_functions.contains(&prog_word.text))
        {
            state.vars.clear_all();
            state.unknown = true;
            return false;
        }
        if parent_prog == "eval" {
            state.cwd = local_cwd;
            state.unknown = local_unknown;
            state.vars.clear_all();
        }
        advance_directory(
            &mut state.cwd,
            &mut state.unknown,
            &mut state.tentative_cwd,
            parent_prog,
            parent_args,
            &state.vars,
            false,
            self.jobs,
        );
        self.apply_builtin_effects(parent_prog, parent_args, parent_suffix, state, top_level)
    }

    /// Rule B + Rule C on any `ast::Assignment`: fail closed immediately if RHS
    /// touches `data_dir` or `credentials`; taint + mark `unknown` on reserved
    /// env vars; bind ONLY clean top-level non-append scalar literals.
    fn inspect_and_bind_assignment(
        &self,
        a: &ast::Assignment,
        state: &mut ExecState,
        allow_bind: bool,
    ) -> bool {
        let name = a.name.base_name();
        match &a.value {
            ast::AssignmentValue::Scalar(w) => {
                let exp = expand_assignment_rhs(&w.value, &state.vars);
                if self.touches_data_or_credentials(&exp, &state.cwd) {
                    return true;
                }
                if is_reserved_env(name) {
                    state.vars.taint(name);
                    state.unknown = true;
                    return false;
                }
                if exp.has_side_effect_assign {
                    state.vars.clear_all();
                    return false;
                }
                if allow_bind
                    && !a.append
                    && matches!(a.name, ast::AssignmentName::VariableName(_))
                    && !exp.dynamic
                {
                    state.vars.set(name.to_owned(), exp.text);
                } else {
                    state.vars.taint(name);
                }
            }
            ast::AssignmentValue::Array(items) => {
                for (_, w) in items {
                    let exp = expand_assignment_rhs(&w.value, &state.vars);
                    if self.touches_data_or_credentials(&exp, &state.cwd) {
                        return true;
                    }
                }
                if is_reserved_env(name) {
                    state.unknown = true;
                }
                state.vars.taint(name);
            }
        }
        false
    }

    /// Rule A + Rule B + Rule C for shell builtins that mutate variables.
    fn apply_builtin_effects(
        &self,
        program: &str,
        args: &[ExpandedWord],
        suffix: &[(&str, Option<&ast::Assignment>)],
        state: &mut ExecState,
        top_level: bool,
    ) -> bool {
        match program {
            "export" => {
                let mut options = true;
                let mut allow_bind = top_level;
                for (arg, (raw, parsed_assign)) in args.iter().zip(suffix.iter()) {
                    if options && arg.text == "--" {
                        options = false;
                        continue;
                    }
                    if options && arg.text.starts_with('-') && arg.text.len() > 1 {
                        allow_bind = false;
                        continue;
                    }
                    if let Some(a) = parsed_assign {
                        if self.inspect_and_bind_assignment(a, state, allow_bind) {
                            return true;
                        }
                    } else if let Some((lhs, rhs)) = raw.split_once('=') {
                        let (name, append) = lhs
                            .strip_suffix('+')
                            .map_or((lhs, false), |trimmed| (trimmed, true));
                        let exp = expand_assignment_rhs(rhs, &state.vars);
                        if self.touches_data_or_credentials(&exp, &state.cwd) {
                            return true;
                        }
                        if is_reserved_env(name) {
                            state.vars.taint(name);
                            state.unknown = true;
                        } else if allow_bind && !append && is_valid_ident(name) && !exp.dynamic {
                            state.vars.set(name.to_owned(), exp.text);
                        } else if is_valid_ident(name) {
                            state.vars.taint(name);
                        } else {
                            state.vars.clear_all();
                        }
                    } else if arg.dynamic {
                        state.vars.clear_all();
                    }
                }
                false
            }
            "declare" | "typeset" | "local" | "readonly" => {
                for (raw, parsed_assign) in suffix {
                    if let Some(a) = parsed_assign {
                        if self.inspect_and_bind_assignment(a, state, false) {
                            return true;
                        }
                    } else if let Some((lhs, rhs)) = raw.split_once('=') {
                        let name = lhs.strip_suffix('+').unwrap_or(lhs);
                        let exp = expand_assignment_rhs(rhs, &state.vars);
                        if self.touches_data_or_credentials(&exp, &state.cwd) {
                            return true;
                        }
                        if is_reserved_env(name) {
                            state.unknown = true;
                        }
                    }
                }
                state.vars.clear_all();
                false
            }
            "unset" => {
                let mut options = true;
                for arg in args {
                    if options && arg.text == "--" {
                        options = false;
                        continue;
                    }
                    if options && arg.text.starts_with('-') && arg.text.len() > 1 {
                        continue;
                    }
                    if is_reserved_env(&arg.text) {
                        state.unknown = true;
                    }
                    if arg.dynamic || !is_valid_ident(&arg.text) {
                        state.vars.clear_all();
                        return false;
                    }
                    state.vars.taint(&arg.text);
                }
                false
            }
            "read" | "mapfile" | "readarray" | "getopts" => {
                state.vars.clear_all();
                false
            }
            "printf"
                if args
                    .iter()
                    .any(|a| a.text == "-v" || a.text.starts_with("-v")) =>
            {
                state.vars.clear_all();
                args.iter()
                    .any(|a| self.touches_data_or_credentials(a, &state.cwd))
            }
            "source" | "." => {
                state.vars.clear_all();
                state.unknown = true;
                false
            }
            _ => false,
        }
    }

    fn touches_data_or_credentials(&self, word: &ExpandedWord, cwd: &Path) -> bool {
        if path_shape(&word.text, self.data) || path_shape(&word.raw, self.data) {
            // Clear only when the data segment precedes every variable:
            // `$HOME/.../credentials/$FILE` may point anywhere.
            return !self.clear_only
                || clear_path_shape(&word.text, self.data)
                || clear_path_shape(&word.raw, self.data);
        }
        resolve_expanded(&Resolver::new(cwd.to_owned()), word).is_some_and(|(path, _)| {
            let resolved = crate::paths::existing(&path).ok();
            std::iter::once(path.as_path())
                .chain(resolved.as_deref())
                .any(|p| {
                    self.credentials.iter().any(|dir| {
                        p.starts_with(dir) || dir.parent().is_some_and(|data| p.starts_with(data))
                    })
                })
                && (!self.clear_only || !word.has_unexpanded_var)
        })
    }

    fn walk_redirects(
        &self,
        redirects: &[ast::IoRedirect],
        state: &ExecState,
        depth: usize,
        ctx: &mut WalkCtx<'_>,
    ) -> bool {
        redirects
            .iter()
            .any(|r| self.walk_redirect(r, state, depth, ctx))
    }

    fn walk_redirect(
        &self,
        redirect: &ast::IoRedirect,
        state: &ExecState,
        depth: usize,
        ctx: &mut WalkCtx<'_>,
    ) -> bool {
        match redirect {
            ast::IoRedirect::File(_, _, target) => match target {
                ast::IoFileRedirectTarget::Filename(w)
                | ast::IoFileRedirectTarget::Duplicate(w) => {
                    self.walk_redirect_target(&w.value, state, depth, ctx)
                }
                ast::IoFileRedirectTarget::ProcessSubstitution(_, sub) => {
                    let mut sub_state = state.clone();
                    self.walk_compound_list(&sub.list, &mut sub_state, false, depth + 1, ctx)
                }
                ast::IoFileRedirectTarget::Fd(_) => false,
            },
            ast::IoRedirect::OutputAndError(w, _) => {
                self.walk_redirect_target(&w.value, state, depth, ctx)
            }
            ast::IoRedirect::HereString(_, w) => {
                self.walk_word_substitutions(&w.value, false, state, depth, ctx)
            }
            ast::IoRedirect::HereDocument(_, doc) => {
                doc.requires_expansion
                    && self.walk_word_substitutions(&doc.doc.value, true, state, depth, ctx)
            }
        }
    }

    fn walk_redirect_target(
        &self,
        word: &str,
        state: &ExecState,
        depth: usize,
        ctx: &mut WalkCtx<'_>,
    ) -> bool {
        if self.walk_word_substitutions(word, false, state, depth, ctx) {
            return true;
        }
        let expanded = expand_word(word, &state.vars);
        self.word_expanded(&expanded, &state.cwd, state.unknown, false)
    }

    fn walk_word_substitutions(
        &self,
        raw_word: &str,
        heredoc: bool,
        state: &ExecState,
        depth: usize,
        ctx: &mut WalkCtx<'_>,
    ) -> bool {
        let Some(bodies) = command_substitutions(raw_word, heredoc) else {
            return !self.clear_only;
        };
        for body in bodies {
            let mut sub = state.clone();
            if self.command(&body, ctx.shell, &mut sub, depth + 3, ctx.steps) {
                return true;
            }
        }
        false
    }

    #[allow(clippy::too_many_arguments)]
    fn argv(
        &self,
        program: &str,
        args: &[ExpandedWord],
        cwd: &mut PathBuf,
        unknown: &mut bool,
        vars: &mut VarEnv,
        defined_functions: &mut BTreeSet<String>,
        has_dynamic_function_def: &mut bool,
        depth: usize,
        ctx: &mut WalkCtx<'_>,
    ) -> bool {
        if self.interactive && touches(cwd, self.credentials, true) {
            return !self.clear_only || touches(cwd, self.credentials, false);
        }
        if program.chars().any(char::is_whitespace) {
            let nested = std::iter::once(program.to_owned())
                .chain(
                    args.iter()
                        .map(|arg| format!("'{}'", arg.text.replace('\'', "'\\''"))),
                )
                .collect::<Vec<_>>()
                .join(" ");
            let mut sub = ExecState::new(cwd.clone(), *unknown);
            return self.command(&nested, "sh", &mut sub, depth + 3, ctx.steps);
        }
        if program == "git" {
            let mut at = 0;
            while at < args.len() && args[at].text.starts_with('-') {
                let target = if args[at].text == "-C" {
                    at += 1;
                    args.get(at)
                        .map(|w| resolve_expanded(&Resolver::new(cwd.clone()), w))
                } else {
                    args[at]
                        .text
                        .strip_prefix("-C")
                        .filter(|s| !s.is_empty())
                        .map(|t| resolve_text(&Resolver::new(cwd.clone()), t, vars))
                };
                if let Some(Some((dir, _))) = target {
                    *cwd = dir;
                }
                if args.get(at).is_some_and(|arg| {
                    matches!(
                        arg.text.as_str(),
                        "-c" | "--git-dir" | "--work-tree" | "--namespace"
                    )
                }) {
                    at += 1;
                }
                at += 1;
            }
        }
        if program == "eval" {
            let joined = args
                .iter()
                .map(|w| w.text.as_str())
                .collect::<Vec<_>>()
                .join(" ");
            let mut eval_state = ExecState {
                cwd: cwd.clone(),
                unknown: *unknown,
                tentative_cwd: false,
                vars: vars.clone(),
                defined_functions: defined_functions.clone(),
                has_dynamic_function_def: *has_dynamic_function_def,
            };
            let hit = self.command(&joined, "sh", &mut eval_state, depth + 3, ctx.steps);
            let dynamic_eval = args.iter().any(|w| w.dynamic);
            *cwd = eval_state.cwd;
            *unknown = eval_state.unknown || dynamic_eval;
            defined_functions.extend(eval_state.defined_functions);
            *has_dynamic_function_def |= eval_state.has_dynamic_function_def || dynamic_eval;
            vars.clear_all();
            return hit;
        }
        if matches!(program, "bash" | "sh" | "zsh" | "dash")
            && let Some(pair) = args.windows(2).find(|pair| {
                pair[0].text.starts_with('-')
                    && !pair[0].text.starts_with("--")
                    && pair[0].text.contains('c')
            })
        {
            let mut sub = ExecState::new(cwd.clone(), *unknown);
            return self.command(&pair[1].text, program, &mut sub, depth + 3, ctx.steps);
        }
        if program == "secret-tool"
            || (matches!(program, "dbus-send" | "gdbus" | "busctl" | "qdbus")
                && args
                    .iter()
                    .any(|arg| arg.text.contains("org.freedesktop.secrets")))
        {
            return true;
        }
        if matches!(program, "python" | "python3" | "node" | "perl" | "ruby")
            && (args.windows(2).any(|pair| {
                matches!(pair[0].text.as_str(), "-c" | "-e")
                    && self.script(&pair[1].text, cwd, *unknown, vars)
            }) || (ctx.raw.contains("<<") && self.script(ctx.raw, cwd, *unknown, vars)))
        {
            return true;
        }
        if program == "echo"
            || (program == "printf"
                && !args
                    .iter()
                    .any(|a| a.text == "-v" || a.text.starts_with("-v")))
        {
            // `echo` and non-`-v` `printf` never open path arguments themselves;
            // only unquoted shell globbing / pathname expansion can enumerate files.
            return args
                .iter()
                .filter(|arg| arg.unquoted_glob_risk)
                .any(|arg| self.word_expanded(arg, cwd, *unknown, false));
        }
        if program == "find" {
            // Predicates may name files too, and each -exec argv is a program.
            if args
                .iter()
                .any(|word| self.word_expanded(word, cwd, *unknown, false))
            {
                return true;
            }
            let mut at = 0;
            while at < args.len() {
                if matches!(
                    args[at].text.as_str(),
                    "-exec" | "-execdir" | "-ok" | "-okdir"
                ) {
                    let start = at + 1;
                    at = start;
                    while at < args.len() && !matches!(args[at].text.as_str(), ";" | "+") {
                        at += 1;
                    }
                    let nested = args[start..at]
                        .iter()
                        .map(|word| format!("'{}'", word.text.replace('\'', "'\\''")))
                        .collect::<Vec<_>>()
                        .join(" ");
                    let mut sub = ExecState::new(cwd.clone(), *unknown);
                    if self.command(&nested, "sh", &mut sub, depth + 3, ctx.steps) {
                        return true;
                    }
                }
                at += 1;
            }
        }
        let roots = search_roots(program, args);
        let recursive = recursive_program(program, args)
            || roots
                .as_ref()
                .is_some_and(|roots| roots.uncertain || roots.recursive);
        if roots.as_ref().is_some_and(|roots| roots.implicit)
            && recursive
            && (*unknown || touches(cwd, self.credentials, true))
        {
            return !self.clear_only;
        }
        let hit = match roots {
            Some(roots) => roots
                .paths
                .iter()
                .any(|path| self.search_path(path, cwd, *unknown, recursive)),
            None => args
                .iter()
                .any(|word| self.word_expanded(word, cwd, *unknown, recursive)),
        };
        if hit {
            return true;
        }
        if matches!(program, "cd" | "pushd")
            && let CdAction::Change(target) = parse_cd_action(program, args, vars)
            && let Some((dir, dynamic)) = resolve_expanded(&Resolver::new(cwd.clone()), &target)
        {
            if (self.jobs && self.sensitive_directory(&dir))
                || touches(&dir, self.credentials, dynamic)
            {
                return !self.clear_only || (!dynamic && touches(&dir, self.credentials, false));
            }
            *cwd = dir;
        }
        false
    }

    fn search_path(
        &self,
        path: &SearchPath<'_>,
        cwd: &Path,
        unknown: bool,
        recursive: bool,
    ) -> bool {
        match path {
            SearchPath::Word(word) => self.word_expanded(word, cwd, unknown, recursive),
            SearchPath::Attached {
                text,
                prefix_len,
                parent,
            } => {
                if path_shape(text, self.data) {
                    return !self.clear_only || clear_path_shape(text, self.data);
                }
                let sliced_pos = parent
                    .first_dynamic_pos
                    .map(|p| p.saturating_sub(*prefix_len));
                let sliced = ExpandedWord {
                    text: (*text).to_owned(),
                    raw: (*text).to_owned(),
                    dynamic: parent.dynamic && sliced_pos.is_some(),
                    first_dynamic_pos: sliced_pos,
                    multi_component: parent.multi_component,
                    unquoted_glob_risk: parent.unquoted_glob_risk,
                    has_unexpanded_var: parent.has_unexpanded_var,
                    has_side_effect_assign: false,
                };
                self.word_expanded(&sliced, cwd, unknown, recursive)
            }
        }
    }

    fn sensitive_directory(&self, path: &Path) -> bool {
        let home = code_config::user_home();
        self.credentials.iter().any(|dir| {
            path.starts_with(dir)
                || dir.parent().is_some_and(|data| {
                    data.starts_with(path)
                        && data.ancestors().take(3).any(|ancestor| ancestor == path)
                        && path != Path::new("/")
                        && home.as_deref() != Some(path)
                })
        })
    }

    fn word_raw(
        &self,
        raw: &str,
        cwd: &Path,
        unknown: bool,
        recursive: bool,
        vars: &VarEnv,
    ) -> bool {
        let expanded = expand_word(raw, vars);
        self.word_expanded(&expanded, cwd, unknown, recursive)
    }

    fn word_text(&self, text: &str, cwd: &Path, unknown: bool, recursive: bool) -> bool {
        if path_shape(text, self.data) {
            return !self.clear_only || clear_path_shape(text, self.data);
        }
        let word = ExpandedWord {
            text: text.to_owned(),
            raw: text.to_owned(),
            dynamic: text.contains(['*', '?', '[', '$', '`', '{', '}', '~']),
            first_dynamic_pos: text.find(['*', '?', '[', '$', '`', '{', '}', '~']),
            multi_component: text.contains("**") || text.contains(['$', '`', '~']),
            unquoted_glob_risk: text.contains(['*', '?', '[', '$', '`']),
            has_unexpanded_var: text.contains(['$', '`']),
            has_side_effect_assign: false,
        };
        self.word_expanded(&word, cwd, unknown, recursive)
    }

    fn word_expanded(
        &self,
        word: &ExpandedWord,
        cwd: &Path,
        unknown: bool,
        recursive: bool,
    ) -> bool {
        if path_shape(&word.text, self.data) || path_shape(&word.raw, self.data) {
            // Clear only when the data segment precedes every variable:
            // `$HOME/.../credentials/$FILE` may point anywhere.
            return !self.clear_only
                || clear_path_shape(&word.text, self.data)
                || clear_path_shape(&word.raw, self.data);
        }
        if word.dynamic_wsmp_suffix() {
            return !self.clear_only;
        }
        let expanded = word.text.as_str();
        if unknown
            && !Path::new(expanded).is_absolute()
            && (recursive
                || word.dynamic
                || Path::new(expanded)
                    .components()
                    .any(|part| part.as_os_str() == "credentials")
                || self.credentials.iter().any(|dir| dir.ends_with(expanded)))
        {
            return !self.clear_only;
        }
        resolve_expanded(&Resolver::new(cwd.to_owned()), word).is_some_and(|(path, dynamic)| {
            let full = if Path::new(expanded).is_absolute() {
                PathBuf::from(expanded)
            } else {
                cwd.join(expanded)
            };
            let deep = word.multi_component
                || expanded.starts_with('~')
                || self
                    .credentials
                    .iter()
                    .any(|dir| full.components().count() > dir.components().count());
            (touches(&path, self.credentials, recursive || (dynamic && deep))
                || (unknown
                    && Path::new(expanded).is_absolute()
                    && self
                        .credentials
                        .iter()
                        .any(|dir| dir.parent().is_some_and(|data| path.starts_with(data)))))
                // A glob under a literal credentials prefix is clear, but a
                // word reached through an unknown variable or command
                // substitution (`$DIR/token` from a credentials cwd) is only
                // possible: static-prefix resolution must not promote it.
                && (!self.clear_only
                    || (!word.has_unexpanded_var && literal_touch(&path, self.credentials)))
        })
    }

    fn script(&self, text: &str, cwd: &Path, unknown: bool, vars: &VarEnv) -> bool {
        let words = || {
            text.split(|c: char| {
                c.is_whitespace() || matches!(c, '\'' | '"' | '(' | ')' | ';' | ',' | '=')
            })
        };
        let changes_cwd = ["os.chdir", "process.chdir", "Dir.chdir", "chdir"]
            .iter()
            .any(|call| text.contains(call));
        (!self.clear_only && sensitive_identifier(text))
            || (!self.clear_only
                && changes_cwd
                && words().any(|word| {
                    Path::new(word)
                        .components()
                        .any(|part| part.as_os_str() == "credentials")
                        || Path::new(word)
                            .file_name()
                            .is_some_and(|name| name == "wsmp.json")
                }))
            || (path_shape(text, self.data)
                && (!self.clear_only || clear_path_shape(text, self.data)))
            || text
                .split(|c: char| {
                    c.is_whitespace() || matches!(c, '\'' | '"' | '(' | ')' | ';' | ',' | '=')
                })
                .filter(|word| word.contains('/'))
                .any(|word| self.word_raw(word, cwd, unknown, false, vars))
    }
}

fn sensitive_identifier(text: &str) -> bool {
    let mut quote = None;
    let mut escaped = false;
    let mut word = String::new();
    for ch in text.chars().chain(std::iter::once(' ')) {
        if escaped {
            escaped = false;
            continue;
        }
        if ch == '\\' {
            escaped = true;
            continue;
        }
        if let Some(end) = quote {
            if ch == end {
                quote = None;
            }
            continue;
        }
        if ch.is_alphanumeric() || ch == '_' {
            word.push(ch);
            continue;
        }
        if matches!(word.as_str(), "secretstorage" | "keyring") {
            return true;
        }
        word.clear();
        if matches!(ch, '\'' | '"') {
            quote = Some(ch);
        }
    }
    false
}

fn basename(program: &str) -> &str {
    Path::new(program)
        .file_name()
        .and_then(|p| p.to_str())
        .unwrap_or(program)
}

/// Apply wrapper options before interpreting the wrapped command's operands.
fn execution<'a>(
    mut program: &'a str,
    mut args: &'a [ExpandedWord],
    mut cwd: PathBuf,
    mut inspect_word: impl FnMut(&ExpandedWord, &Path) -> bool,
    mut inspect_text: impl FnMut(&str, &Path) -> bool,
) -> Option<(&'a str, &'a [ExpandedWord], PathBuf)> {
    'wrappers: loop {
        if program.chars().any(char::is_whitespace) {
            break;
        }
        program = basename(program);
        if !matches!(
            program,
            "env"
                | "command"
                | "exec"
                | "timeout"
                | "nice"
                | "nohup"
                | "stdbuf"
                | "xargs"
                | "sudo"
                | "doas"
                | "setsid"
                | "time"
                | "watch"
                | "flock"
                | "builtin"
        ) {
            break;
        }
        if program == "command"
            && args
                .iter()
                .any(|arg| matches!(arg.text.as_str(), "-v" | "-V"))
        {
            break;
        }
        let original_cwd = cwd.clone();
        let mut at = 0;
        while let Some(arg) = args.get(at) {
            let text = arg.text.as_str();
            if text == "--" {
                at += 1;
                break;
            }
            if (program == "env" && matches!(text, "-S" | "--split-string"))
                || (program == "env" && text.starts_with("--split-string="))
            {
                if args[..at].iter().any(|item| {
                    inspect_text(
                        item.text
                            .split_once('=')
                            .map_or(item.text.as_str(), |(_, value)| value),
                        &original_cwd,
                    )
                }) {
                    return None;
                }
                if text.contains('=') {
                    program = text.split_once('=').unwrap().1;
                    args = &args[at + 1..];
                } else {
                    program = args.get(at + 1)?.text.as_str();
                    args = &args[at + 2..];
                }
                continue 'wrappers;
            }
            if ((program == "env" && text == "-C") || (program == "sudo" && text == "-D"))
                || (matches!(program, "env" | "sudo") && text == "--chdir")
            {
                if let Some(dir) = args
                    .get(at + 1)
                    .and_then(|dir| resolve_expanded(&Resolver::new(cwd.clone()), dir))
                {
                    cwd = dir.0;
                }
                at += 2;
            } else if let Some(target) = text
                .strip_prefix("--chdir=")
                .filter(|_| matches!(program, "env" | "sudo"))
                .or_else(|| {
                    text.strip_prefix("-C")
                        .filter(|s| program == "env" && !s.is_empty())
                })
                .or_else(|| {
                    text.strip_prefix("-D")
                        .filter(|s| program == "sudo" && !s.is_empty())
                })
            {
                if let Some(dir) =
                    resolve_text(&Resolver::new(cwd.clone()), target, &VarEnv::default())
                {
                    cwd = dir.0;
                }
                at += 1;
            } else if wrapper_value(program, text) {
                at += 2;
            } else if text.starts_with('-') || (program == "env" && text.contains('=')) {
                at += 1;
            } else {
                break;
            }
        }
        if matches!(program, "timeout" | "flock") {
            at += 1;
        }
        if args[..at.min(args.len())].iter().any(|item| {
            item.text.split_once('=').map_or_else(
                || inspect_word(item, &original_cwd),
                |(_, value)| inspect_text(value, &original_cwd),
            )
        }) {
            return None;
        }
        let Some(next) = args.get(at) else {
            break;
        };
        if inspect_word(next, &cwd) {
            return None;
        }
        program = next.text.as_str();
        args = &args[at + 1..];
    }
    Some((program, args, cwd))
}

fn parent_program<'a>(mut program: &'a str, args: &'a [ExpandedWord]) -> (&'a str, usize) {
    let mut offset = 0;
    while matches!(basename(program), "command" | "builtin") {
        let Some(next) = args.get(offset) else {
            break;
        };
        if basename(program) == "command" && matches!(next.text.as_str(), "-v" | "-V") {
            break;
        }
        if next.text.starts_with('-') {
            offset += 1;
            continue;
        }
        program = next.text.as_str();
        offset += 1;
    }
    (basename(program), offset)
}

/// Persist only shell builtins' directory changes between job inputs.
pub(crate) fn advance_job_cwd(cwd: &mut PathBuf, unknown: &mut bool, text: &str) {
    // Rule C: any assignment or unset of HOME/XDG_DATA_HOME/COCKPIT_CODE_HOME/CDPATH marks cwd unknown.
    let mut prev_unset = false;
    for tok in text
        .split(|c: char| c.is_whitespace() || matches!(c, ';' | '&' | '|' | '(' | ')' | '{' | '}'))
        .filter(|s| !s.is_empty())
    {
        if tok
            .split_once('=')
            .is_some_and(|(lhs, _)| is_reserved_env(lhs.strip_suffix('+').unwrap_or(lhs)))
            || (prev_unset && is_reserved_env(tok))
        {
            *unknown = true;
            return;
        }
        if tok == "unset" {
            prev_unset = true;
        } else if !tok.starts_with('-') {
            prev_unset = false;
        }
    }
    if text.contains(['(', ')'])
        && text
            .split(|c: char| c.is_whitespace() || matches!(c, '(' | ')' | '{' | '}' | ';'))
            .any(|word| matches!(word, "cd" | "pushd" | "popd"))
    {
        *unknown = true;
        return;
    }
    let program = match parse_program_bounded(text, "bash") {
        ParseOutcome::Parsed(program) => program,
        ParseOutcome::NestingExceeded => {
            *unknown = true;
            return;
        }
        ParseOutcome::Unparseable => {
            if text
                .split_whitespace()
                .any(|word| matches!(word, "cd" | "pushd" | "popd"))
            {
                *unknown = true;
            }
            return;
        }
    };
    let vars = VarEnv::default();
    let mut tentative = false;
    for complete in &program.complete_commands {
        for ast::CompoundListItem(and_or, _) in &complete.0 {
            let pipelines = std::iter::once(&and_or.first).chain(and_or.additional.iter().map(
                |item| match item {
                    ast::AndOr::And(p) | ast::AndOr::Or(p) => p,
                },
            ));
            for pipeline in pipelines {
                if pipeline.seq.len() != 1 {
                    continue;
                }
                match &pipeline.seq[0] {
                    Command::Simple(sc) => {
                        let Some(raw_program) = sc.word_or_name.as_ref() else {
                            continue;
                        };
                        let prog = expand_word(&raw_program.value, &vars);
                        let mut expanded = Vec::new();
                        if let Some(suffix) = &sc.suffix {
                            for item in &suffix.0 {
                                if let CommandPrefixOrSuffixItem::Word(w) = item {
                                    expanded.push(expand_word(&w.value, &vars));
                                }
                            }
                        }
                        let (program, offset) = parent_program(&prog.text, &expanded);
                        advance_directory(
                            cwd,
                            unknown,
                            &mut tentative,
                            program,
                            &expanded[offset..],
                            &vars,
                            false,
                            true,
                        );
                    }
                    Command::Compound(_, _) | Command::Function(_) => {
                        if text
                            .split(|c: char| {
                                c.is_whitespace() || matches!(c, '(' | ')' | '{' | '}' | ';')
                            })
                            .any(|word| matches!(word, "cd" | "pushd" | "popd"))
                        {
                            *unknown = true;
                            return;
                        }
                    }
                }
            }
        }
    }
}

enum CdAction {
    Change(ExpandedWord),
    /// `pushd -n` pushes onto the directory stack without changing `cwd`.
    NoOp,
    Unknown,
}

/// Strictly parse `cd` / `pushd` flags and positional operands. Returns
/// `Unknown` on `popd`, unrecognized options, `cd -`, `pushd` stack rotation
/// (`+N`/`-N` or 0 operands), or >1 positional operand (which Bash rejects,
/// staying in the previous directory). Returns `NoOp` for `pushd -n`, which
/// never changes `cwd`.
fn parse_cd_action(program: &str, args: &[ExpandedWord], vars: &VarEnv) -> CdAction {
    if program == "popd" {
        return CdAction::Unknown;
    }
    let mut options = true;
    let mut no_cd = false;
    let mut operands: Vec<&ExpandedWord> = Vec::new();
    for arg in args {
        let text = arg.text.as_str();
        if options && text == "--" {
            options = false;
            continue;
        }
        if options && text.starts_with('-') && text.len() > 1 {
            let flags = &text[1..];
            let valid = match program {
                "cd" => flags.chars().all(|c| matches!(c, 'L' | 'P' | 'e' | '@')),
                "pushd" if flags == "n" => {
                    no_cd = true;
                    true
                }
                _ => false,
            };
            if !valid {
                return CdAction::Unknown;
            }
            continue;
        }
        if program == "pushd" && text.starts_with('+') {
            return if no_cd {
                CdAction::NoOp
            } else {
                CdAction::Unknown
            };
        }
        operands.push(arg);
    }
    if operands.len() > 1 {
        return CdAction::Unknown;
    }
    if no_cd {
        return CdAction::NoOp;
    }
    match operands.first() {
        Some(target) if target.text == "-" => CdAction::Unknown,
        Some(target) => CdAction::Change((*target).clone()),
        None if program == "cd" => CdAction::Change(expand_word("~", vars)),
        None => CdAction::Unknown,
    }
}

#[allow(clippy::too_many_arguments)]
fn advance_directory(
    cwd: &mut PathBuf,
    unknown: &mut bool,
    tentative_cwd: &mut bool,
    program: &str,
    args: &[ExpandedWord],
    vars: &VarEnv,
    scoped: bool,
    require_existing: bool,
) {
    if !matches!(program, "cd" | "pushd" | "popd") {
        return;
    }
    if scoped {
        *unknown = true;
        return;
    }
    let target = match parse_cd_action(program, args, vars) {
        CdAction::Change(target) => target,
        CdAction::NoOp => return,
        CdAction::Unknown => {
            *unknown = true;
            return;
        }
    };
    let resolved = resolve_expanded(&Resolver::new(cwd.clone()), &target);
    if let Some((dir, false)) = resolved.filter(|(dir, _)| !require_existing || dir.is_dir()) {
        let absolute = Path::new(&target.text).is_absolute();
        if !*unknown || absolute {
            *tentative_cwd |= !dir.is_dir();
            *cwd = dir;
            *unknown = false;
        }
    } else {
        *unknown = true;
    }
}

fn wrapper_value(program: &str, option: &str) -> bool {
    match program {
        "env" => matches!(option, "-u" | "--unset"),
        "exec" => option == "-a",
        "timeout" => matches!(option, "-k" | "--kill-after" | "-s" | "--signal"),
        "nice" => matches!(option, "-n" | "--adjustment"),
        "stdbuf" => matches!(
            option,
            "-i" | "-o" | "-e" | "--input" | "--output" | "--error"
        ),
        "xargs" => matches!(
            option,
            "-a" | "--arg-file"
                | "-E"
                | "-I"
                | "-L"
                | "-n"
                | "--max-args"
                | "--max-lines"
                | "--max-chars"
                | "--process-slot-var"
                | "-P"
                | "--max-procs"
                | "-s"
                | "-d"
                | "--delimiter"
                | "-J"
                | "-R"
                | "-S"
        ),
        "sudo" => matches!(
            option,
            "-u" | "-g" | "-h" | "-p" | "-C" | "-D" | "--user" | "--group" | "--chdir"
        ),
        "doas" => matches!(option, "-u" | "-C"),
        "watch" => matches!(option, "-n" | "--interval"),
        "flock" => matches!(option, "-w" | "--wait" | "-E"),
        _ => false,
    }
}

/// The clear half of `path_shape`: the shape is literal up to and after
/// `credentials` -- no part may carry an expansion, because one before the
/// credentials segment may name another directory and one after it (a
/// variable tail like `$FILE`) may leave it. Globs stay inside, so a glob
/// under a literal credentials prefix keeps the hit clear.
fn clear_path_shape(word: &str, data: &Path) -> bool {
    let text = word.replace(['\'', '"', ' ', '+'], "");
    let parts: Vec<&str> = text
        .split('/')
        .filter(|part| !part.is_empty() && *part != ".")
        .collect();
    [
        Some("cockpit-code"),
        data.file_name().and_then(|p| p.to_str()),
    ]
    .into_iter()
    .flatten()
    .any(|name| {
        parts
            .windows(2)
            .position(|pair| pair[0] == name && pair[1] == "credentials")
            .is_some_and(|_| {
                parts
                    .iter()
                    .all(|part| !part.contains(['$', '`', '~', '{', '}']))
            })
    })
}

/// Whether a word names the data directory's credentials directory by shape.
fn path_shape(word: &str, data: &Path) -> bool {
    let text = word.replace(['\'', '"', ' ', '+'], "");
    let text = text
        .split('/')
        .filter(|part| !part.is_empty() && *part != ".")
        .collect::<Vec<_>>()
        .join("/");
    [
        Some("cockpit-code"),
        data.file_name().and_then(|p| p.to_str()),
    ]
    .into_iter()
    .flatten()
    .any(|name| {
        text.match_indices(&format!("{name}/credentials"))
            .any(|(at, _)| {
                (at == 0
                    || !text[..at]
                        .ends_with(|c: char| c.is_alphanumeric() || matches!(c, '_' | '-')))
                    && text[at + name.len() + "/credentials".len()..]
                        .chars()
                        .next()
                        .is_none_or(|c| !c.is_alphanumeric() && !matches!(c, '_' | '-'))
            })
    })
}

fn resolve_text(resolver: &Resolver, word: &str, vars: &VarEnv) -> Option<(PathBuf, bool)> {
    resolve_expanded(resolver, &expand_word(word, vars))
}

fn resolve_expanded(resolver: &Resolver, word: &ExpandedWord) -> Option<(PathBuf, bool)> {
    if !word.dynamic {
        if word.text.is_empty() {
            return None;
        }
        return resolver
            .resolve_literal(&word.text)
            .ok()
            .map(|path| (path, false));
    }
    let prefix = word.static_prefix();
    let dir_prefix = prefix.rsplit_once('/').map_or(
        if word.text.starts_with('~') { "/" } else { "." },
        |(parent, _)| if parent.is_empty() { "/" } else { parent },
    );
    if dir_prefix.is_empty() {
        return None;
    }
    resolver
        .resolve_literal(dir_prefix)
        .ok()
        .map(|path| (path, true))
}

/// A literal path inside the credentials directory: the clear half of a
/// search hit.
fn literal_touch(path: &Path, credentials: &[PathBuf]) -> bool {
    touches(path, credentials, false)
}

/// Inside the credentials directory, or (for a search) above it.
/// Symlinks are followed, so an alias of the data directory counts too.
fn touches(path: &Path, credentials: &[PathBuf], search: bool) -> bool {
    let resolved = crate::paths::existing(path).ok();
    std::iter::once(path)
        .chain(resolved.as_deref())
        .any(|path| {
            credentials
                .iter()
                .any(|dir| path.starts_with(dir) || (search && dir.starts_with(path)))
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::schema::ToolCall;
    use serde_json::json;

    #[test]
    fn wsmp_job_cwd_resolves_each_input_and_ignores_command_local_directories() {
        if std::env::var_os("WSMP_JOB_CWD_CHILD").is_none() {
            let home = tempfile::tempdir().unwrap();
            // macOS temp dirs live under /var, a symlink to /private/var.
            let home = home.path().canonicalize().unwrap();
            let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "permissions::credential_stores::tests::wsmp_job_cwd_resolves_each_input_and_ignores_command_local_directories", "--nocapture"])
            .env("WSMP_JOB_CWD_CHILD", "1").env("HOME", &home)
            .output().unwrap();
            let output = String::from_utf8_lossy(&status.stdout);
            // The child must really run this test (a stale path runs none).
            assert!(
                status.status.success() && output.contains("1 passed"),
                "{output}"
            );
            return;
        }
        let root = PathBuf::from(std::env::var_os("HOME").unwrap())
            .canonicalize()
            .unwrap();
        let data = root.join(".local/share/cockpit-code");
        std::fs::create_dir_all(data.join("credentials")).unwrap();
        let mut cwd = root.join("project");
        std::fs::create_dir(&cwd).unwrap();
        let mut unknown = false;
        advance_job_cwd(&mut cwd, &mut unknown, "cd ~");
        assert_eq!(cwd, PathBuf::from(std::env::var_os("HOME").unwrap()));
        assert!(!unknown);
        assert_eq!(cwd, root);
        let operation = |text: &str| {
            PreparedOperation::metadata(
                ToolCall {
                    id: "cwd".into(),
                    name: "jobs".into(),
                    complete: true,
                    arguments: json!({"action":"input", "chars":text}),
                },
                root.clone(),
                None,
            )
        };
        for text in [
            "cd .local/share/cockpit-code && grep -r refresh .",
            "cd .local/share/cockpit-code && cat */wsmp.json",
        ] {
            assert!(requires_approval_in_job(
                &operation(text),
                &data,
                Some((cwd.clone(), unknown, false))
            ));
        }
        advance_job_cwd(
            &mut cwd,
            &mut unknown,
            "builtin cd .local/share/cockpit-code",
        );
        assert_eq!(cwd, data);
        assert!(!unknown);
        assert!(requires_approval_in_job(
            &operation("cat */wsmp.json"),
            &data,
            Some((cwd.clone(), unknown, false))
        ));
        advance_job_cwd(&mut cwd, &mut unknown, &format!("cd {}", root.display()));
        for text in [
            "grep -C 3 pattern file",
            "command cd ${HOME}",
            "builtin cd $HOME",
            "git -C /tmp status",
            "env -C /tmp pwd",
            "sudo -D /tmp pwd",
        ] {
            advance_job_cwd(&mut cwd, &mut unknown, text);
            assert_eq!(cwd, root);
            assert!(!unknown);
        }
        assert!(!requires_approval_in_job(
            &operation("cat config/credentials/*.yml.enc"),
            &data,
            Some((cwd.clone(), unknown, false))
        ));
        assert!(requires_approval_in_job(
            &operation("popd; cat */wsmp.json"),
            &data,
            Some((cwd.clone(), false, false))
        ));
        for text in [
            "cd $somewhere",
            "cd -",
            "popd",
            "(cd /tmp)",
            "f() { cd /tmp; }",
            "HOME=/tmp",
            "CDPATH=/tmp",
        ] {
            advance_job_cwd(&mut cwd, &mut unknown, text);
            assert!(unknown, "{text}");
            assert!(requires_approval_in_job(
                &operation("grep -r refresh ."),
                &data,
                Some((cwd.clone(), unknown, false))
            ));
            advance_job_cwd(&mut cwd, &mut unknown, &format!("cd {}", root.display()));
            assert!(!unknown);
        }
    }
}
