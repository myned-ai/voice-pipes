"""The source measures: each is shown counting what it should and nothing else."""

import sys
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[2]))

from codehealth.repo import ROOT, _rule_list, glob_regex, kind_of, known_long_functions, known_metric_debt, percentile  # noqa: E402
from codehealth.source import count_params, mask, measure  # noqa: E402


class Mask(unittest.TestCase):
    def test_comments_and_string_contents_are_blanked_in_place(self):
        src = 'let a = "x { y"; // not { code\nlet b = 1; /* { */\n'
        out = mask(src)
        self.assertEqual(len(out), len(src))
        self.assertEqual(out.count("\n"), src.count("\n"))
        self.assertNotIn("{", out)
        self.assertIn("let b = 1;", out)

    def test_a_slash_pair_inside_a_string_is_not_a_comment(self):
        out = mask('let url = "http://x"; let after = 1;')
        self.assertIn("let after = 1;", out)

    def test_raw_strings_and_lifetimes(self):
        out = mask('fn f<\'a>(x: &\'a str) -> &\'a str { r#"} " {"# }')
        self.assertEqual(out.count("{"), 1)
        self.assertEqual(out.count("}"), 1)
        self.assertIn("'a", out)

    def test_a_brace_in_a_char_literal_is_not_a_block(self):
        self.assertEqual(mask("let c = '{';").count("{"), 0)


class Functions(unittest.TestCase):
    def one(self, src, **kwargs):
        fns = measure(src, **kwargs).functions
        self.assertEqual(len(fns), 1, fns)
        return fns[0]

    def test_code_lines_run_from_the_opening_to_the_closing_brace(self):
        f = self.one("fn f() {\n    // a comment\n\n    let a = 1;\n    a\n}\n")
        self.assertEqual((f.line, f.body_start, f.end_line), (1, 1, 6))
        self.assertEqual(f.code_lines, 4)  # the two brace lines and two statements

    def test_a_multi_line_signature_is_not_counted_as_body(self):
        f = self.one("pub async fn f(\n    a: u32,\n    b: u32,\n) -> u32 {\n    a + b\n}\n")
        self.assertEqual(f.code_lines, 3)  # the brace line, one statement, the closing brace
        self.assertEqual(f.params, 2)

    def test_nesting_counts_blocks_inside_the_body(self):
        flat = self.one("fn f() {\n    let a = 1;\n}\n")
        self.assertEqual(flat.nesting, 0)
        deep = self.one("fn f() {\n    if a {\n        for x in y {\n            g();\n        }\n    }\n}\n")
        self.assertEqual(deep.nesting, 2)

    def test_a_brace_in_a_string_does_not_end_the_function(self):
        f = self.one('fn f() {\n    let s = "}";\n    g();\n}\n')
        self.assertEqual(f.end_line, 4)

    def test_a_declaration_without_a_body_is_not_a_function(self):
        self.assertEqual(measure("trait T {\n    fn f(&self);\n}\n").functions, [])

    def test_a_where_clause_is_part_of_the_signature(self):
        f = self.one("fn f<T>(x: T) -> T\nwhere\n    T: Clone,\n{\n    x\n}\n")
        self.assertEqual((f.body_start, f.code_lines), (4, 3))

    def test_test_code_is_told_from_production_code(self):
        src = (
            "fn prod() {\n    a().unwrap();\n}\n"
            "#[cfg(test)]\nmod tests {\n    fn helper() {\n        b().unwrap();\n    }\n"
            "    #[test]\n    fn checks() {\n        c().unwrap();\n    }\n}\n"
        )
        m = measure(src)
        by_name = {f.name: f for f in m.functions}
        self.assertFalse(by_name["prod"].is_test)
        self.assertTrue(by_name["helper"].is_test)
        self.assertFalse(by_name["helper"].test_attr)
        self.assertTrue(by_name["checks"].test_attr)
        self.assertEqual(m.panicky, [2])  # only the production unwrap

    def test_a_tokio_test_is_a_test(self):
        f = self.one("#[tokio::test(flavor = \"multi_thread\")]\nasync fn t() {\n    g().await;\n}\n")
        self.assertTrue(f.test_attr)

    def test_a_whole_test_file_has_no_production_unwraps(self):
        m = measure("fn helper() {\n    a().unwrap();\n}\n", whole_file_is_test=True)
        self.assertEqual(m.panicky, [])
        self.assertTrue(m.functions[0].is_test)


class Params(unittest.TestCase):
    def test_self_is_not_a_parameter(self):
        self.assertEqual(count_params("f(&self, a: u32)"), 1)
        self.assertEqual(count_params("f(&mut self)"), 0)
        self.assertEqual(count_params("f(self: Arc<Self>, a: u32, b: u32)"), 2)

    def test_commas_inside_types_do_not_split(self):
        self.assertEqual(count_params("f(a: HashMap<String, u32>, b: (u8, u8), c: [u8; 2])"), 3)

    def test_generic_bounds_with_parentheses_are_not_the_parameter_list(self):
        self.assertEqual(count_params("f<F: Fn(u32, u32) -> u32>(g: F, x: u32)"), 2)

    def test_a_closure_type_with_an_arrow(self):
        self.assertEqual(count_params("f(g: impl Fn(u8) -> Vec<u8>, x: u32)"), 2)

    def test_no_parameters(self):
        self.assertEqual(count_params("f()"), 0)


class RepoHelpers(unittest.TestCase):
    def test_globs(self):
        self.assertTrue(glob_regex("plugins/**").match("plugins/stt/x/src/lib.rs"))
        self.assertTrue(glob_regex("**/generated/**").match("a/b/generated/c.rs"))
        self.assertTrue(glob_regex("a/*.rs").match("a/b.rs"))
        self.assertFalse(glob_regex("a/*.rs").match("a/b/c.rs"))
        self.assertFalse(glob_regex("clippy.toml").match("x/clippy.toml"))

    def test_kinds(self):
        self.assertEqual(kind_of("a/src/x.rs"), "prod")
        self.assertEqual(kind_of("a/src/tests/x.rs"), "test")
        self.assertEqual(kind_of("a/tests/x.rs"), "test")
        self.assertEqual(kind_of("a/benches/x.rs"), "test")
        self.assertEqual(kind_of("a/src/test_support.rs"), "test")
        self.assertEqual(kind_of("a/Cargo.toml"), "other")

    def test_percentile_is_nearest_rank(self):
        self.assertEqual(percentile([1, 2, 3, 4, 5, 6, 7, 8, 9, 10], 90), 9)
        self.assertEqual(percentile([5], 50), 5)
        self.assertIsNone(percentile([], 50))


class AgreesWithTheWorkspaceRule(unittest.TestCase):
    """The measure and `workspace_rules.rs` must name the same long functions."""

    def test_the_long_functions_are_the_listed_ones(self):
        listed = known_long_functions()
        if not listed:
            self.skipTest("LONG_FUNCTIONS not found")
        found = set()
        for path in {p for p, _ in listed}:
            text = (ROOT / path).read_text(encoding="utf-8")
            for f in measure(text).functions:
                if not f.is_test and f.code_lines > 100:
                    found.add((path, f.name))
        self.assertEqual(found, set(listed))


class RuleLists(unittest.TestCase):
    def test_entries_keep_their_strings_and_the_comment_above_them(self):
        text = (
            'const ONE: &[&str] = &["a_key"];\n'
            "const PAIRS: &[(&str, &str)] = &[\n"
            "    // Why the first\n    // is listed.\n"
            '    ("a.rs", "first"),\n'
            '    (\n        "long/path/b.rs",\n        "second",\n    ),\n'
            "];\n"
        )
        self.assertEqual(_rule_list(text, "ONE"), [("", ["a_key"])])
        self.assertEqual(
            _rule_list(text, "PAIRS"),
            [("Why the first is listed.", ["a.rs", "first"]), ("", ["long/path/b.rs", "second"])],
        )
        self.assertEqual(_rule_list(text, "ABSENT"), [])

    def test_the_metric_lists_in_this_repo_are_read(self):
        debt = known_metric_debt()
        self.assertTrue(all(len(e) == 2 for _, e in debt["ZERO_DEFAULTS_IN_METRIC_WRITERS"]))
        self.assertTrue(all(e[0].startswith("voice-pipes-") for _, e in debt["STAND_IN_CONFORMANCE"]))


if __name__ == "__main__":
    unittest.main()
