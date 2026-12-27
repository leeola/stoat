use tree_sitter::Language;
use tree_sitter_language::LanguageFn;

// SAFETY: each symbol is the entry point a tree-sitter grammar crate links in,
// and every one of them takes no arguments and returns the grammar's static
// language pointer, which is the signature declared here.
unsafe extern "C" {
    fn tree_sitter_rust() -> *const ();
    fn tree_sitter_json() -> *const ();
    fn tree_sitter_toml() -> *const ();
    fn tree_sitter_yaml() -> *const ();
    fn tree_sitter_ron() -> *const ();
    fn tree_sitter_csv() -> *const ();
    fn tree_sitter_bash() -> *const ();
    fn tree_sitter_fish() -> *const ();
    fn tree_sitter_git_commit() -> *const ();
    fn tree_sitter_markdown() -> *const ();
    fn tree_sitter_markdown_inline() -> *const ();
}

pub fn rust() -> Language {
    // SAFETY: from_raw takes a function that returns a tree-sitter language
    // pointer, which is what the grammar's entry point returns.
    Language::new(unsafe { LanguageFn::from_raw(tree_sitter_rust) })
}

pub fn json() -> Language {
    // SAFETY: from_raw takes a function that returns a tree-sitter language
    // pointer, which is what the grammar's entry point returns.
    Language::new(unsafe { LanguageFn::from_raw(tree_sitter_json) })
}

pub fn toml() -> Language {
    // SAFETY: from_raw takes a function that returns a tree-sitter language
    // pointer, which is what the grammar's entry point returns.
    Language::new(unsafe { LanguageFn::from_raw(tree_sitter_toml) })
}

pub fn yaml() -> Language {
    // SAFETY: from_raw takes a function that returns a tree-sitter language
    // pointer, which is what the grammar's entry point returns.
    Language::new(unsafe { LanguageFn::from_raw(tree_sitter_yaml) })
}

pub fn ron() -> Language {
    // SAFETY: from_raw takes a function that returns a tree-sitter language
    // pointer, which is what the grammar's entry point returns.
    Language::new(unsafe { LanguageFn::from_raw(tree_sitter_ron) })
}

pub fn csv() -> Language {
    // SAFETY: from_raw takes a function that returns a tree-sitter language
    // pointer, which is what the grammar's entry point returns.
    Language::new(unsafe { LanguageFn::from_raw(tree_sitter_csv) })
}

pub fn bash() -> Language {
    // SAFETY: from_raw takes a function that returns a tree-sitter language
    // pointer, which is what the grammar's entry point returns.
    Language::new(unsafe { LanguageFn::from_raw(tree_sitter_bash) })
}

pub fn fish() -> Language {
    // SAFETY: from_raw takes a function that returns a tree-sitter language
    // pointer, which is what the grammar's entry point returns.
    Language::new(unsafe { LanguageFn::from_raw(tree_sitter_fish) })
}

pub fn git_commit() -> Language {
    // SAFETY: from_raw takes a function that returns a tree-sitter language
    // pointer, which is what the grammar's entry point returns.
    Language::new(unsafe { LanguageFn::from_raw(tree_sitter_git_commit) })
}

pub fn markdown() -> Language {
    // SAFETY: from_raw takes a function that returns a tree-sitter language
    // pointer, which is what the grammar's entry point returns.
    Language::new(unsafe { LanguageFn::from_raw(tree_sitter_markdown) })
}

pub fn markdown_inline() -> Language {
    // SAFETY: from_raw takes a function that returns a tree-sitter language
    // pointer, which is what the grammar's entry point returns.
    Language::new(unsafe { LanguageFn::from_raw(tree_sitter_markdown_inline) })
}

#[cfg(test)]
mod tests {
    use super::{
        bash, csv, fish, git_commit, json, markdown, markdown_inline, ron, rust, toml, yaml,
    };
    use tree_sitter::{Parser, Tree};

    #[test]
    fn loads_rust() {
        let mut p = Parser::new();
        p.set_language(&rust()).unwrap();
        let tree = p.parse("fn main() {}", None).unwrap();
        assert_eq!(tree.root_node().kind(), "source_file");
    }

    #[test]
    fn loads_json() {
        let mut p = Parser::new();
        p.set_language(&json()).unwrap();
        let tree = p.parse("{}", None).unwrap();
        assert_eq!(tree.root_node().kind(), "document");
    }

    #[test]
    fn loads_toml() {
        let mut p = Parser::new();
        p.set_language(&toml()).unwrap();
        let tree = p.parse("a = 1\n", None).unwrap();
        assert_eq!(tree.root_node().kind(), "document");
    }

    #[test]
    fn loads_yaml() {
        let mut p = Parser::new();
        p.set_language(&yaml()).unwrap();
        let tree = p.parse("a: 1\n", None).unwrap();
        assert_eq!(tree.root_node().kind(), "stream");
    }

    /// YAML lets a string in quotes go on in any column below its first line,
    /// and an error there takes the keys after the string out of the tree.
    ///
    /// The texts have each part of a string at the start of a line, and each
    /// character that may stand behind its closing quote.
    #[test]
    fn yaml_string_in_quotes_goes_on_in_any_column() {
        let texts = [
            ("a:\n  b: \"x\ny\"\n  c: 1\n", 3),
            ("a: 'x\ny'\nb: 1\nc: 2\n", 3),
            ("a: \"x\n\"\nb: 1\n", 2),
            ("- run: \"x\n\\x41\"\n  b: 1\n", 2),
            ("a: \"x\n\\\ny\"\nb: 1\n", 2),
            ("a: 'x\n''y\n'\nb: 1\n", 2),
            ("a: \"x \\\" y\n\\\"\"\nb: 1\n", 2),
            ("a: \"x\n---\"\nb: 'x\n.'\nc: 1\n", 3),
            ("a: ['x\ny', 1]\nb: 2\n", 2),
            ("a: [{'x\ny': 'x\ny'}, 'x\ny']\nb: 'x\ny' # n\n", 2),
        ];
        let read = texts.map(|(text, _)| yaml_keys(text));
        assert_eq!(read, texts.map(|(_, keys)| (false, keys)));
    }

    fn yaml_tree(text: &str) -> Tree {
        let mut p = Parser::new();
        p.set_language(&yaml()).unwrap();
        p.parse(text, None).unwrap()
    }

    /// Whether the tree has an error, and its count of keys.
    fn yaml_keys(text: &str) -> (bool, usize) {
        let tree = yaml_tree(text);
        let root = tree.root_node();
        let keys = root.to_sexp().matches("(block_mapping_pair").count();
        (root.has_error(), keys)
    }

    /// The scanner counts rows and columns by itself. A count that wraps makes an
    /// error or takes a key into the value above it, so the keys are counted too.
    ///
    /// The line above the records puts a tag at the start of row 32,768. The
    /// scanner compares the row of a tag with that of the key behind it.
    #[test]
    fn yaml_past_32767_lines_or_columns_parses() {
        let read = [
            format!("# note\n{}", "- a: 1\n  !t b: 2\n".repeat(20_000)),
            format!("a: {} # note\nb: 1\n", "x".repeat(32_764)),
            format!("- {}: 1\n  b: 1\n", "x".repeat(32_766)),
            format!("a: [\n{}1]\nb: 1\n", " ".repeat(40_000)),
        ]
        .map(|text| yaml_keys(&text));
        assert_eq!(read, [(false, 40_000), (false, 2), (false, 2), (false, 2)]);
    }

    /// The scanner saves an indent in 16 bits. A block that stands further in is
    /// valid YAML, but a wrapped indent would take the lines below into the block
    /// with no word of it.
    #[test]
    fn yaml_blocks_past_column_32767_parse_with_an_error() {
        let pad = " ".repeat(40_000);
        let errors = [
            format!("{pad}- x\n{pad}- y\n"),
            format!("a:\n{pad}b:\nc: 1\n"),
            format!("a: |\n{pad}text\nb: 1\n"),
        ]
        .map(|text| yaml_tree(&text).root_node().has_error());
        assert_eq!(errors, [true; 3]);
    }

    /// The scanner saves its open blocks into a buffer of 1,024 bytes, and
    /// tree-sitter aborts the process over a scanner that writes past it.
    #[test]
    fn yaml_nested_past_the_scanner_state_parses_with_an_error() {
        let errors = [200, 300].map(|levels| {
            let text = format!("{}1\n", "- ".repeat(levels));
            yaml_tree(&text).root_node().has_error()
        });
        assert_eq!(errors, [false, true]);
    }

    /// A list may stand in the column of its own key, so a dash there starts
    /// the next item or the next key. The keys are counted, since a key that
    /// goes into the value above it makes no error.
    ///
    /// The line below tells a key from an item that lacks the blank behind its
    /// dash, so the texts have each kind of line that may stand below a key.
    #[test]
    fn yaml_key_with_a_dash_ends_a_list_in_its_column() {
        let texts = [
            ("steps:\n- 4\n-O2: fast\nname: demo\n", 3),
            ("a:\n- 4\n-1.5: 2\n", 2),
            ("a:\n- 4\n---b: 1\n", 2),
            ("m:\n  a:\n  - 4\n  -b: 1\n", 3),
            ("a:\n-b: 1\n", 2),
            ("a:\n- -b: 1\n", 2),
            ("a:\n- 4\n-b:\n- 5\n", 2),
            ("a:\n- 4\n-b: !t\n- 5\n", 2),
            ("a:\n- 4\n-b: \"x\n- y\"\n", 2),
            ("a:\n- 4\n-b: |\n  y: 1\n", 2),
            ("a:\n- 4\n-b: [\n  {y: 1}]\n", 2),
            ("a:\n- 4\n-b: x\n  y # z: 1\n", 2),
            ("a:\n- 4\n-b: 1\nx y: 2\n", 3),
            ("a:\n- 4\n-b: 1\n-c: 2\n", 3),
            ("- a:\n  - 4\n  -b: 1\n- c: 2\n", 3),
        ];
        let read = texts.map(|(text, _)| yaml_keys(text));
        assert_eq!(read, texts.map(|(_, keys)| (false, keys)));
    }

    /// Each quote mark opens a block. The scanner saves its open blocks into a
    /// buffer of 1,024 bytes, and tree-sitter aborts the process over a scanner
    /// that writes past it.
    #[test]
    fn markdown_nested_past_the_scanner_state_parses_with_an_error() {
        let mut p = Parser::new();
        p.set_language(&markdown()).unwrap();
        let errors = [200, 300].map(|levels| {
            let text = format!("{} text\n", ">".repeat(levels));
            p.parse(text, None).unwrap().root_node().has_error()
        });
        assert_eq!(errors, [false, true]);
    }

    #[test]
    fn loads_ron() {
        let mut p = Parser::new();
        p.set_language(&ron()).unwrap();
        let tree = p.parse("Foo(a: 1)", None).unwrap();
        assert_eq!(tree.root_node().kind(), "source_file");
    }

    #[test]
    fn loads_csv() {
        let mut p = Parser::new();
        p.set_language(&csv()).unwrap();
        let tree = p.parse("a,b\n1,2\n", None).unwrap();
        assert_eq!(tree.root_node().kind(), "csv");
    }

    #[test]
    fn loads_bash() {
        let mut p = Parser::new();
        p.set_language(&bash()).unwrap();
        let tree = p.parse("echo hi\n", None).unwrap();
        assert_eq!(tree.root_node().kind(), "program");
    }

    #[test]
    fn loads_fish() {
        let mut p = Parser::new();
        p.set_language(&fish()).unwrap();
        let tree = p.parse("echo hi\n", None).unwrap();
        assert_eq!(tree.root_node().kind(), "program");
    }

    #[test]
    fn loads_git_commit() {
        let mut p = Parser::new();
        p.set_language(&git_commit()).unwrap();
        let tree = p.parse("feat: x\n", None).unwrap();
        assert_eq!(tree.root_node().kind(), "source");
    }

    #[test]
    fn loads_markdown() {
        let mut p = Parser::new();
        p.set_language(&markdown()).unwrap();
        let tree = p.parse("# Title\n", None).unwrap();
        assert_eq!(tree.root_node().kind(), "document");
    }

    #[test]
    fn loads_markdown_inline() {
        let mut p = Parser::new();
        p.set_language(&markdown_inline()).unwrap();
        let tree = p.parse("**bold**", None).unwrap();
        assert_eq!(tree.root_node().kind(), "inline");
    }
}
