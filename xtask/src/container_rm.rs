//! Static-scan lint for container `rm` calls omitting anonymous-volume cleanup
//! (spec #4542 / ticket #4543).
//!
//! Rejects container removal invocations (`rm` or `container rm`) in Rust
//! sources that omit `--volumes` or `-v` (including combined short flags such
//! as `-fv`), while permitting explicit named-volume teardown (`volume rm`) and
//! `run --rm`.
#![expect(
    clippy::disallowed_methods,
    reason = "xtask is synchronous; the blocking-fs ban targets async crates (STYLE.md)"
)]

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use anyhow::{Context as _, Result};
use syn::punctuated::Punctuated;
use syn::spanned::Spanned as _;
use syn::visit::{self, Visit};
use syn::{
    Block, Expr, ExprCall, ExprLit, ExprMacro, ExprMethodCall, ExprPath, ExprReference, Lit, Local,
    Pat, Stmt, Token,
};

use crate::check::Finding;
use crate::tree;

/// Roots scanned for container `rm` command invocations.
const SCAN_ROOTS: [&str; 5] = [
    "crates",
    "xtask",
    "goodfetch-bench",
    "proving-ground",
    "conformance",
];

pub(crate) fn check(root: &Path) -> Result<Vec<Finding>> {
    let mut findings = Vec::new();
    for scan_root in SCAN_ROOTS {
        let dir = root.join(scan_root);
        if !dir.is_dir() {
            continue;
        }
        for path in tree::files(root, scan_root)? {
            if !should_scan(&path) {
                continue;
            }
            let source = std::fs::read_to_string(root.join(&path))
                .with_context(|| format!("reading {path}"))?;
            scan_source(&path, &source, &mut findings)?;
        }
    }
    findings.sort_by(|a, b| a.subject.cmp(&b.subject).then(a.kind.cmp(b.kind)));
    Ok(findings)
}

fn should_scan(path: &str) -> bool {
    if Path::new(path).extension().is_none_or(|ext| ext != "rs") {
        return false;
    }
    !path.contains("/generated/")
        && !path.contains("/tests/it/fixtures/")
        && !path.contains("/tests/fixtures/")
}

fn scan_source(path: &str, source: &str, findings: &mut Vec<Finding>) -> Result<()> {
    let file = syn::parse_file(source).with_context(|| format!("parsing {path}"))?;
    let mut visitor = ContainerRmVisitor {
        path,
        findings,
        seen: BTreeSet::new(),
    };
    visitor.visit_file(&file);
    Ok(())
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum ArgToken {
    Lit(String),
    Dynamic,
}

#[derive(Default)]
struct VarCommand {
    non_container: bool,
    first_arg_line: Option<usize>,
    args: Vec<ArgToken>,
}

struct ContainerRmVisitor<'a> {
    path: &'a str,
    findings: &'a mut Vec<Finding>,
    seen: BTreeSet<usize>,
}

impl ContainerRmVisitor<'_> {
    fn check_tokens(&mut self, line: usize, tokens: &[ArgToken]) {
        let rest = match tokens {
            [ArgToken::Lit(first), rest @ ..] if first == "rm" => rest,
            [ArgToken::Lit(first), ArgToken::Lit(second), rest @ ..]
                if first == "container" && second == "rm" =>
            {
                rest
            }
            _ => return,
        };
        let has_volumes = rest
            .iter()
            .any(|token| matches!(token, ArgToken::Lit(flag) if is_volumes_flag(flag)));
        if !has_volumes && self.seen.insert(line) {
            self.findings.push(Finding::new(
                "container-rm-missing-volumes",
                format!("{}:{line}", self.path),
                "container `rm` call omits `--volumes` (or `-v`), which leaks anonymous volumes on teardown",
            ));
        }
    }

    fn inspect_chain(&mut self, expr: &Expr) {
        let (root, calls) = unwind_method_chain(expr);
        let mut tokens = Vec::new();
        let mut first_arg_line = None;
        for call in &calls {
            collect_call_args(call, &mut tokens, &mut first_arg_line);
        }
        if !tokens.is_empty() && !is_known_non_container_command(root) {
            let line = first_arg_line.unwrap_or_else(|| expr.span().start().line);
            self.check_tokens(line, &tokens);
        }
        self.visit_expr(root);
        for call in calls {
            for arg in &call.args {
                self.visit_expr(arg);
            }
        }
    }

    fn flush_var(&mut self, vars: &mut BTreeMap<String, VarCommand>, name: &str) {
        if let Some(var) = vars.remove(name)
            && !var.non_container
            && let Some(line) = var.first_arg_line
        {
            self.check_tokens(line, &var.args);
        }
    }

    fn record_var_chain(&mut self, vars: &mut BTreeMap<String, VarCommand>, expr: &Expr) -> bool {
        let (root, calls) = unwind_method_chain(expr);
        let Some(ident) = path_ident(root) else {
            return false;
        };
        if calls.is_empty()
            || !calls
                .iter()
                .any(|call| call.method == "arg" || call.method == "args")
        {
            return false;
        }
        let entry = vars.entry(ident).or_default();
        for call in &calls {
            collect_call_args(call, &mut entry.args, &mut entry.first_arg_line);
        }
        for call in calls {
            for arg in &call.args {
                self.visit_expr(arg);
            }
        }
        true
    }
}

impl<'ast> Visit<'ast> for ContainerRmVisitor<'_> {
    fn visit_block(&mut self, block: &'ast Block) {
        let mut vars: BTreeMap<String, VarCommand> = BTreeMap::new();
        for stmt in &block.stmts {
            match stmt {
                Stmt::Local(Local {
                    pat,
                    init: Some(init),
                    ..
                }) => {
                    let local_name = local_ident(pat);
                    let (root, calls) = unwind_method_chain(&init.expr);
                    if let Some(ident) = local_name.as_deref()
                        && let Some(program) = command_new_program(root)
                    {
                        self.flush_var(&mut vars, ident);
                        let mut entry = VarCommand {
                            non_container: program.is_known_non_container(),
                            first_arg_line: None,
                            args: Vec::new(),
                        };
                        for call in &calls {
                            collect_call_args(call, &mut entry.args, &mut entry.first_arg_line);
                        }
                        vars.insert(ident.to_owned(), entry);
                        self.visit_expr(root);
                        for call in calls {
                            for arg in &call.args {
                                self.visit_expr(arg);
                            }
                        }
                        if let Some((_, diverge)) = &init.diverge {
                            self.visit_expr(diverge);
                        }
                        continue;
                    }
                    if self.record_var_chain(&mut vars, &init.expr) {
                        if let Some(ident) = local_name.as_deref() {
                            self.flush_var(&mut vars, ident);
                        }
                        if let Some((_, diverge)) = &init.diverge {
                            self.visit_expr(diverge);
                        }
                        continue;
                    }
                    if let Some(ident) = local_name.as_deref() {
                        self.flush_var(&mut vars, ident);
                    }
                    visit::visit_stmt(self, stmt);
                }
                Stmt::Expr(expr, _) => {
                    if self.record_var_chain(&mut vars, expr) {
                        continue;
                    }
                    self.visit_expr(expr);
                }
                _ => visit::visit_stmt(self, stmt),
            }
        }
        let remaining: Vec<String> = vars.keys().cloned().collect();
        for name in remaining {
            self.flush_var(&mut vars, &name);
        }
    }

    fn visit_expr(&mut self, expr: &'ast Expr) {
        if matches!(expr, Expr::MethodCall(_)) {
            self.inspect_chain(expr);
            return;
        }
        visit::visit_expr(self, expr);
    }
}

fn unwind_method_chain(mut expr: &Expr) -> (&Expr, Vec<&ExprMethodCall>) {
    let mut calls = Vec::new();
    loop {
        match peel_wrappers(expr) {
            Expr::MethodCall(call) => {
                calls.push(call);
                expr = &call.receiver;
            }
            Expr::Try(try_expr) => {
                expr = &try_expr.expr;
            }
            Expr::Await(await_expr) => {
                expr = &await_expr.base;
            }
            other => {
                expr = other;
                break;
            }
        }
    }
    calls.reverse();
    (expr, calls)
}

fn collect_call_args(
    call: &ExprMethodCall,
    tokens: &mut Vec<ArgToken>,
    first_arg_line: &mut Option<usize>,
) {
    if call.method == "arg"
        && let Some(arg) = call.args.first()
    {
        if first_arg_line.is_none() {
            *first_arg_line = Some(call.method.span().start().line);
        }
        tokens.push(expr_to_token(arg));
    } else if call.method == "args"
        && let Some(arg) = call.args.first()
    {
        if first_arg_line.is_none() {
            *first_arg_line = Some(call.method.span().start().line);
        }
        collect_args_list(arg, tokens);
    }
}

fn collect_args_list(expr: &Expr, tokens: &mut Vec<ArgToken>) {
    match peel_wrappers(expr) {
        Expr::Array(array) => {
            for elem in &array.elems {
                tokens.push(expr_to_token(elem));
            }
        }
        Expr::Macro(ExprMacro { mac, .. })
            if mac
                .path
                .segments
                .last()
                .is_some_and(|seg| seg.ident == "vec") =>
        {
            if let Ok(elems) = mac.parse_body_with(Punctuated::<Expr, Token![,]>::parse_terminated)
            {
                for elem in &elems {
                    tokens.push(expr_to_token(elem));
                }
            }
        }
        _ => {}
    }
}

fn expr_to_token(expr: &Expr) -> ArgToken {
    match peel_wrappers(expr) {
        Expr::Lit(ExprLit {
            lit: Lit::Str(lit), ..
        }) => ArgToken::Lit(lit.value()),
        _ => ArgToken::Dynamic,
    }
}

fn peel_wrappers(mut expr: &Expr) -> &Expr {
    loop {
        match expr {
            Expr::Reference(ExprReference { expr: inner, .. }) => expr = inner,
            Expr::Group(group) => expr = &group.expr,
            Expr::Paren(paren) => expr = &paren.expr,
            _ => return expr,
        }
    }
}

enum CommandProgram {
    Literal(String),
    Dynamic,
}

impl CommandProgram {
    fn is_known_non_container(&self) -> bool {
        matches!(self, Self::Literal(name) if !matches!(name.as_str(), "podman" | "docker"))
    }
}

/// If `expr` is a `Command::new(...)` call (with any module prefix), returns
/// whether its first argument names a string-literal program or a dynamic one.
fn command_new_program(expr: &Expr) -> Option<CommandProgram> {
    let Expr::Call(ExprCall { func, args, .. }) = peel_wrappers(expr) else {
        return None;
    };
    let Expr::Path(ExprPath { path, .. }) = func.as_ref() else {
        return None;
    };
    let mut segments = path.segments.iter().rev();
    let (Some(last), Some(prev)) = (segments.next(), segments.next()) else {
        return None;
    };
    if last.ident != "new" || prev.ident != "Command" {
        return None;
    }
    let program = match args.first().map(peel_wrappers) {
        Some(Expr::Lit(ExprLit {
            lit: Lit::Str(lit), ..
        })) => CommandProgram::Literal(lit.value()),
        _ => CommandProgram::Dynamic,
    };
    Some(program)
}

/// Returns true when `expr` is `Command::new("...")` naming a literal program
/// that is neither `"podman"` nor `"docker"` (for example `"git"` or `"rm"`).
fn is_known_non_container_command(expr: &Expr) -> bool {
    command_new_program(expr).is_some_and(|program| program.is_known_non_container())
}

fn local_ident(pat: &Pat) -> Option<String> {
    match pat {
        Pat::Ident(ident) => Some(ident.ident.to_string()),
        Pat::Type(typed) => local_ident(&typed.pat),
        _ => None,
    }
}

fn path_ident(expr: &Expr) -> Option<String> {
    let Expr::Path(ExprPath { path, .. }) = peel_wrappers(expr) else {
        return None;
    };
    path.get_ident().map(ToString::to_string)
}

fn is_volumes_flag(flag: &str) -> bool {
    if flag == "--volumes" || flag == "--volumes=true" || flag == "-v" {
        return true;
    }
    flag.starts_with('-') && !flag.starts_with("--") && flag[1..].contains('v')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn volumes_flag_matches_long_short_and_combined() {
        assert!(is_volumes_flag("--volumes"));
        assert!(is_volumes_flag("--volumes=true"));
        assert!(is_volumes_flag("-v"));
        assert!(is_volumes_flag("-fv"));
        assert!(is_volumes_flag("-vf"));
        assert!(!is_volumes_flag("--volumes=false"));
        assert!(!is_volumes_flag("-f"));
        assert!(!is_volumes_flag("--force"));
        assert!(!is_volumes_flag("--verbose"));
    }

    #[test]
    fn fails_closed_on_rust_parse_error() {
        let mut findings = Vec::new();
        let err = scan_source(
            "crates/example/tests/broken.rs",
            "fn broken( {",
            &mut findings,
        )
        .expect_err("parse error must fail closed");
        assert!(
            err.to_string()
                .contains("parsing crates/example/tests/broken.rs")
        );
    }
}
