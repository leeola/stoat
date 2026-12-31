use std::path::Path;

fn main() {
    // Path is each repo's directory inside vendor/, mirroring the repo's
    // own internal layout. The two markdown sub-grammars live as siblings
    // inside the upstream tree-sitter-markdown repo.
    compile_grammar("tree-sitter-rust", "tree-sitter-rust", "src", true);
    compile_grammar("tree-sitter-json", "tree-sitter-json", "src", false);
    compile_grammar("tree-sitter-toml", "tree-sitter-toml", "src", true);
    // tree-sitter-grammars/tree-sitter-yaml master,
    // a1c4812a73ec5e089de8e441fdea3a921e8d5079, two commits past v0.7.2. It
    // carries PR 36, which accepts a double-quoted continuation line at any
    // indent. The scanner includes schema.core.c, its default schema, from
    // beside it.
    //
    // The scanner differs from that revision in six ways, and a later copy has
    // to carry each of them over:
    // - In scn_blk_str_bgn and scan, a comment beside a block scalar is no part of its text.
    // - In scan, a key that starts with a dash ends a list in the column of its own key.
    //   scn_dash_key tells such a key from an item that lacks the blank behind its dash.
    // - In scan, scn_dqt_str_cnt and scn_sqt_str_cnt, a string in quotes goes on in any column of a
    //   later line, whatever that line starts with. scn_qot_end finds a string that has no end, and
    //   that one stops at the column of its block, so the keys below it stay in the tree.
    // - In scn_pln_cnt, a tab behind a number, a bool or a null ends it as a blank does.
    // - Rows and columns are int32_t, so a file past line or column 32,767 reads whole. The stack
    //   of indents stays int16_t, and PUSH_IND refuses an indent that it cannot hold.
    // - serialize leaves out the blocks that its buffer has no room for, since tree-sitter aborts
    //   the process over a state past 1,024 bytes.
    compile_grammar("tree-sitter-yaml", "tree-sitter-yaml", "src", true);
    // tree-sitter-grammars/tree-sitter-ron,
    // 78938553b93075e638035f624973083451b29055.
    compile_grammar("tree-sitter-ron", "tree-sitter-ron", "src", true);
    // weartist/rainbow-csv-tree-sitter,
    // d3dbf916446131417e4c2ea9eb8591b23b466d27. The grammar is named csv, so
    // its entry point is tree_sitter_csv though its repo has another name.
    compile_grammar("tree-sitter-csv", "rainbow-csv-tree-sitter", "src", false);
    // tree-sitter/tree-sitter-bash,
    // a06c2e4415e9bc0346c6b86d401879ffb44058f7, the rev the vendored Helix
    // query targets.
    compile_grammar("tree-sitter-bash", "tree-sitter-bash", "src", true);
    // ram02z/tree-sitter-fish,
    // f435b0bd772578c70e5d158b85267bb886316f88, the rev the vendored Helix
    // query targets. Its generator ships parser.h alone, which the scanner
    // includes through the include path.
    compile_grammar("tree-sitter-fish", "tree-sitter-fish", "src", true);
    // the-mikedavis/tree-sitter-git-commit,
    // 5a50da19b3841ac51e9d483cd9c856a85232233d. The grammar has no scanner, and
    // its name is git_commit, so its entry point is tree_sitter_git_commit.
    compile_grammar(
        "tree-sitter-git-commit",
        "tree-sitter-git-commit",
        "src",
        false,
    );
    // The block scanner differs from upstream in serialize, which leaves out the
    // blocks that its buffer has no room for, since tree-sitter aborts the process
    // over a longer state. A later copy has to carry that over.
    compile_grammar(
        "tree-sitter-markdown",
        "tree-sitter-markdown",
        "tree-sitter-markdown/src",
        true,
    );
    compile_grammar(
        "tree-sitter-markdown-inline",
        "tree-sitter-markdown",
        "tree-sitter-markdown-inline/src",
        true,
    );
}

fn compile_grammar(lib_name: &str, repo_dir: &str, src_within_repo: &str, has_scanner: bool) {
    let src = format!("../vendor/{repo_dir}/{src_within_repo}");
    let parser = format!("{src}/parser.c");
    let scanner = format!("{src}/scanner.c");

    let mut build = cc::Build::new();
    build
        .include(&src)
        .file(&parser)
        .warnings(false)
        .flag_if_supported("-Wno-unused-parameter")
        .flag_if_supported("-Wno-unused-but-set-variable")
        .flag_if_supported("-Wno-trigraphs")
        .flag_if_supported("-Wno-unused-value")
        .flag_if_supported("-Wno-implicit-function-declaration");

    if has_scanner && Path::new(&scanner).exists() {
        build.file(&scanner);
    }

    let lib_symbol = lib_name.replace('-', "_");
    build.compile(&lib_symbol);

    println!("cargo:rerun-if-changed={parser}");
    if has_scanner {
        println!("cargo:rerun-if-changed={scanner}");
    }
    println!("cargo:rerun-if-changed={src}/tree_sitter/parser.h");
}
