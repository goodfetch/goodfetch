//! The interrupted-locks check (ADR 0148, ticket #2430): no production code
//! reads past an interrupted lock or bypasses a crate's `sync` module.

use rstest::rstest;

use crate::common::workspace::{Workspace, finding};

const PROD: &str = "crates/goodfetch-future/src/state.rs";
const SYNC: &str = "crates/goodfetch-future/src/sync.rs";

fn workspace(files: &[(&str, &str)]) -> Workspace {
    let workspace = Workspace::from_fixture("empty");
    for (path, source) in files {
        workspace.write(path, source.as_bytes());
    }
    workspace
}

#[test]
fn poison_recovery_in_production_code_fails() {
    let source = "fn read(m: &crate::sync::Mutex<u32>) -> u32 {\n    *m.lock().unwrap_or_else(PoisonError::into_inner)\n}\n";
    let workspace = workspace(&[(PROD, source)]);

    let outcome = workspace.xtask(&["interrupted-locks"]);

    assert_eq!(
        outcome.findings(),
        vec![finding(
            "interrupted-lock-poison-recovery",
            &format!("{PROD}:2")
        )]
    );
    assert_eq!(outcome.code, 1);
}

#[test]
fn poison_recovery_even_inside_sync_module_fails() {
    let source = "fn lock<T>(m: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {\n    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)\n}\n";
    let workspace = workspace(&[(SYNC, source)]);

    let outcome = workspace.xtask(&["interrupted-locks"]);

    assert_eq!(
        outcome.findings(),
        vec![finding(
            "interrupted-lock-poison-recovery",
            &format!("{SYNC}:2")
        )]
    );
    assert_eq!(outcome.code, 1);
}

#[rstest]
#[case::method_call_closure(
    "fn lock<T>(m: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {\n    m.lock().unwrap_or_else(|e| e.into_inner())\n}\n",
    2
)]
#[case::method_call_match(
    "fn lock<T>(m: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {\n    match m.lock() {\n        Ok(g) => g,\n        Err(e) => e.into_inner(),\n    }\n}\n",
    4
)]
#[case::poison_error_type("fn check<T>(_e: std::sync::PoisonError<T>) {}\n", 1)]
fn method_call_poison_recovery_and_poison_error_inside_sync_fail(
    #[case] source: &str,
    #[case] line: usize,
) {
    let workspace = workspace(&[(SYNC, source)]);

    let outcome = workspace.xtask(&["interrupted-locks"]);

    assert_eq!(
        outcome.findings(),
        vec![finding(
            "interrupted-lock-poison-recovery",
            &format!("{SYNC}:{line}")
        )]
    );
    assert_eq!(outcome.code, 1);
}

#[rstest]
#[case::std_mutex("use std::sync::Mutex;\n", 1)]
#[case::std_grouped("use std::sync::{Arc, RwLock};\n", 1)]
#[case::std_multiline_grouped("use std::sync::{\n    Arc,\n    Mutex,\n};\n", 3)]
#[case::std_rwlock_write_guard("use std::sync::RwLockWriteGuard;\n", 1)]
#[case::tokio_mutex("use tokio::sync::Mutex;\n", 1)]
#[case::tokio_grouped("use tokio::sync::{RwLock, Notify};\n", 1)]
#[case::tokio_multiline_grouped("use tokio::sync::{\n    Notify,\n    OwnedMutexGuard,\n};\n", 3)]
#[case::tokio_mapped_guard("use tokio::sync::MappedMutexGuard;\n", 1)]
#[case::tokio_owned_rwlock_guards("use tokio::sync::OwnedRwLockWriteGuard;\n", 1)]
#[case::parking_lot_mutex("use parking_lot::Mutex;\n", 1)]
#[case::parking_lot_grouped("use parking_lot::{\n    RwLock,\n};\n", 2)]
fn raw_locks_outside_sync_module_fail(#[case] source: &str, #[case] line: usize) {
    let workspace = workspace(&[(PROD, source)]);

    let outcome = workspace.xtask(&["interrupted-locks"]);

    assert_eq!(
        outcome.findings(),
        vec![finding("interrupted-lock-raw", &format!("{PROD}:{line}"))]
    );
    assert_eq!(outcome.code, 1);
}

#[test]
fn handling_try_lock_poisoned_outside_sync_fails() {
    let source = "fn check(err: std::sync::TryLockError<()>) {\n    if matches!(err, TryLockError::Poisoned(_)) {}\n}\n";
    let workspace = workspace(&[(PROD, source)]);

    let outcome = workspace.xtask(&["interrupted-locks"]);

    assert_eq!(
        outcome.findings(),
        vec![finding("interrupted-lock-poison", &format!("{PROD}:2"))]
    );
    assert_eq!(outcome.code, 1);
}

#[test]
fn sync_module_wrapping_raw_locks_and_clean_production_code_pass() {
    let sync = "pub(crate) struct Mutex<T>(std::sync::Mutex<T>);\nfn try_read<T>(m: &std::sync::RwLock<T>) -> Option<std::sync::RwLockReadGuard<'_, T>> {\n    match m.try_read() { Ok(g) => Some(g), Err(std::sync::TryLockError::Poisoned(_) | std::sync::TryLockError::WouldBlock) => None }\n}\n";
    let prod = "use crate::sync::Mutex;\nfn read(m: &Mutex<u32>) -> u32 { *m.lock() }\n";
    let workspace = workspace(&[(SYNC, sync), (PROD, prod)]);

    let outcome = workspace.xtask(&["interrupted-locks"]);

    assert_eq!(outcome.findings(), Vec::new());
    assert_eq!(outcome.code, 0);
}

#[rstest]
#[case::unit_tests(
    "crates/goodfetch-future/src/state/tests.rs",
    "use std::sync::Mutex;\n"
)]
#[case::integration_tests("crates/goodfetch-future/tests/it/state.rs", "use std::sync::Mutex;\n")]
#[case::test_support(
    "crates/goodfetch-test-support/src/helper.rs",
    "m.lock().unwrap_or_else(PoisonError::into_inner);\n"
)]
#[case::comment(
    PROD,
    "// Never call PoisonError::into_inner or std::sync::Mutex directly.\nfn clean() {}\n"
)]
#[case::simulation_crate("crates/goodfetch-simulation/src/helper.rs", "use std::sync::Mutex;\n")]
#[case::stub_gateway_crate(
    "crates/goodfetch-stub-gateway/src/helper.rs",
    "use std::sync::Mutex;\n"
)]
#[case::memory_site_crate(
    "crates/foxhound/goodfetch-memory-site/src/helper.rs",
    "use std::sync::Mutex;\n"
)]
#[case::cfg_all_test_mod(
    PROD,
    "#[cfg(all(test, unix))]\nmod unix_tests {\n    use std::sync::Mutex;\n}\n"
)]
#[case::cfg_test_fn_and_impl(
    PROD,
    "struct S;\nimpl S {\n    #[cfg(test)]\n    fn t() -> std::sync::Mutex<u32> { std::sync::Mutex::new(0) }\n}\n#[cfg(all(test, not(loom)))]\nfn helper() -> std::sync::Mutex<u32> { std::sync::Mutex::new(0) }\n"
)]
#[case::non_poison_into_inner_in_sync(
    SYNC,
    "fn unwrap_cell(c: std::cell::Cell<u32>) -> u32 { c.into_inner() }\nfn unwrap_buf(b: std::io::BufWriter<Vec<u8>>) -> Result<Vec<u8>, ()> { b.into_inner().map_err(|_| ()) }\nfn unwrap_local() -> u32 { let c = std::cell::RefCell::new(7); c.into_inner() }\n"
)]
fn non_production_code_and_comments_pass(#[case] path: &str, #[case] source: &str) {
    let workspace = workspace(&[(path, source)]);

    let outcome = workspace.xtask(&["interrupted-locks"]);

    assert_eq!(outcome.findings(), Vec::new());
    assert_eq!(outcome.code, 0);
}

#[test]
fn out_of_line_cfg_test_module_is_skipped() {
    let lib = "#[cfg(all(test, unix))]\nmod lock_helper;\n";
    let helper = "use std::sync::Mutex;\nfn helper() -> Mutex<u32> { Mutex::new(0) }\n";
    let workspace = workspace(&[
        ("crates/goodfetch-future/src/lib.rs", lib),
        ("crates/goodfetch-future/src/lock_helper.rs", helper),
    ]);

    let outcome = workspace.xtask(&["interrupted-locks"]);

    assert_eq!(outcome.findings(), Vec::new());
    assert_eq!(outcome.code, 0);
}

#[rstest]
#[case::if_let_err(
    "fn lock<T>(m: &std::sync::Mutex<T>) -> Option<std::sync::MutexGuard<'_, T>> {\n    if let Err(e) = m.lock() { return Some(e.into_inner()); }\n    None\n}\n",
    2
)]
#[case::unwrap_err_chain(
    "fn lock<T>(m: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {\n    m.lock().unwrap_err().into_inner()\n}\n",
    2
)]
#[case::unwrap_err_binding(
    "fn lock<T>(m: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {\n    let err = m.lock().unwrap_err();\n    err.into_inner()\n}\n",
    3
)]
#[case::saved_recovery_closure(
    "fn lock<T>(m: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {\n    let recover = |e| e.into_inner();\n    m.lock().unwrap_or_else(recover)\n}\n",
    3
)]
#[case::match_guard_poison_recovery(
    "fn lock(m: &std::sync::Mutex<bool>) -> bool {\n    match m.lock() {\n        Ok(guard) => *guard,\n        Err(e) if *e.into_inner() => true,\n        Err(_) => false,\n    }\n}\n",
    4
)]
#[case::match_guarded_arm_body_poison_recovery(
    "fn lock(flag: bool, m: &std::sync::Mutex<bool>) -> bool {\n    match m.lock() {\n        Ok(guard) => *guard,\n        Err(e) if flag => *e.into_inner(),\n        Err(_) => false,\n    }\n}\n",
    4
)]
#[case::let_chain_poison_recovery_in_then(
    "fn lock(flag: bool, m: &std::sync::Mutex<()>) {\n    if flag && let Err(e) = m.lock() {\n        let _ = e.into_inner();\n    }\n}\n",
    3
)]
#[case::let_chain_poison_recovery_in_cond(
    "fn lock(m: &std::sync::Mutex<bool>) {\n    if let Err(e) = m.lock() && *e.into_inner() {\n    }\n}\n",
    2
)]
fn additional_poison_recovery_forms_inside_sync_fail(#[case] source: &str, #[case] line: usize) {
    let workspace = workspace(&[(SYNC, source)]);

    let outcome = workspace.xtask(&["interrupted-locks"]);

    assert_eq!(
        outcome.findings(),
        vec![finding(
            "interrupted-lock-poison-recovery",
            &format!("{SYNC}:{line}")
        )]
    );
    assert_eq!(outcome.code, 1);
}
