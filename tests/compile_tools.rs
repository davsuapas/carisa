//! Compilation contract tests for tool authoring and visibility.

#[test]
fn tool_authoring_ui() {
  let tests = trybuild::TestCases::new();
  tests.pass("tests/ui/pass/*.rs");
  tests.compile_fail("tests/ui/fail/*.rs");
}
