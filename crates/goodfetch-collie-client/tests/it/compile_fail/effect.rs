//! Declared Effects (ADRs 0106 and 0112): a body that is not `Send` (e.g.
//! holds an `Rc` across an `.await`) is refused at compile time, and `Effect`
//! is taken by value rather than by reference.
//! Covers: story:11-134, story:11-135

#[test]
fn non_send_body_and_borrowed_effect_do_not_compile() {
    trybuild::TestCases::new().compile_fail("tests/ui/effect/*.rs");
}
