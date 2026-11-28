mod history_tests {
    use stoat::{pane::View, test_harness::TestHarness};

    /// The run prompt's text, for asserting what a recall wrote into it.
    fn prompt_text(h: &TestHarness) -> String {
        let ws = h.stoat.active_workspace();
        let focused = ws.panes.focus();
        let View::Run(id) = ws.panes.pane(focused).view else {
            panic!("the focused pane is not a run pane");
        };
        ws.runs.get(id).expect("run state").input.text(ws)
    }

    /// A run pane with `commands` already submitted in it.
    fn ran(commands: &[&str]) -> TestHarness {
        let mut h = TestHarness::default();
        h.open_run();
        for command in commands {
            h.submit_run(command);
        }
        h
    }

    /// Up walks back through the commands run in this pane, newest first, and
    /// Down walks toward the newest again.
    #[test]
    fn up_and_down_walk_the_commands_this_pane_ran() {
        let mut h = ran(&["ls", "cargo build"]);

        h.type_keys("up");
        assert_eq!(
            prompt_text(&h),
            "cargo build",
            "the newest comes back first"
        );
        h.type_keys("up");
        assert_eq!(prompt_text(&h), "ls", "and the one before it next");
        h.type_keys("down");
        assert_eq!(
            prompt_text(&h),
            "cargo build",
            "Down walks toward the newest"
        );
        h.type_keys("down");
        assert_eq!(
            prompt_text(&h),
            "",
            "and past the newest restores the empty prompt"
        );
    }

    /// Running the same command twice keeps one entry, so a repeated build
    /// does not push the rest of the history out of reach.
    #[test]
    fn a_repeated_command_collapses_to_one_entry() {
        let mut h = ran(&["ls", "cargo build", "cargo build"]);

        h.type_keys("up");
        assert_eq!(prompt_text(&h), "cargo build");
        h.type_keys("up");
        assert_eq!(
            prompt_text(&h),
            "ls",
            "one step past the build reaches what came before it"
        );
    }

    /// The typed text is the needle, so a prefix narrows the walk to the
    /// commands that carry it.
    #[test]
    fn the_typed_text_is_the_needle_the_walk_filters_on() {
        let mut h = ran(&["cargo build", "ls"]);

        h.type_text("car");
        h.type_keys("up");
        assert_eq!(
            prompt_text(&h),
            "cargo build",
            "the needle skips the newer command it does not match"
        );
    }

    /// Editing during a walk ends it, so the next Up captures the edited text
    /// as a fresh needle rather than continuing the old walk.
    #[test]
    fn typing_after_a_recall_recaptures_the_needle() {
        let mut h = ran(&["alpha", "beta"]);

        h.type_keys("up");
        assert_eq!(prompt_text(&h), "beta", "the walk starts at the newest");

        h.type_text("x");
        h.type_keys("up");
        assert_eq!(
            prompt_text(&h),
            "betax",
            "the edit ends the walk, and the new needle matches nothing"
        );
    }
}
