    use super::*;
    use std::{fs, path::PathBuf};

    struct Root(PathBuf);

    impl Root {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!(
                "lyon-patch-{}-{}",
                std::process::id(),
                platform::serial()
            ));
            fs::create_dir(&path).unwrap();
            Self(path)
        }
        fn tools(&self) -> Tools {
            Tools::new(&self.0, true, false).unwrap()
        }
    }
    impl Drop for Root {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    const PATCH: &str = "*** Begin Patch\n*** Add File: nested/new\n+hello\n+world\n*** Update File: a\n@@\n first\n-old\n+new\n@@\n-last\n+end\n*** Delete File: b\n*** End Patch\n";

    #[test]
    fn multiple_files_hunks_and_line_endings() {
        let root = Root::new();
        fs::write(root.0.join("a"), "first\r\nold\r\ngap\r\nlast").unwrap();
        fs::write(root.0.join("b"), "obsolete").unwrap();
        root.tools().apply_patch(PATCH).unwrap();
        assert_eq!(
            fs::read(root.0.join("nested/new")).unwrap(),
            b"hello\nworld\n"
        );
        assert_eq!(
            fs::read(root.0.join("a")).unwrap(),
            b"first\r\nnew\r\ngap\r\nend"
        );
        assert!(!root.0.join("b").exists());
    }

    #[test]
    fn fs_p1_048_patch_matches_first_line_and_preserves_bom() {
        let root = Root::new();
        let tools = root.tools();
        fs::write(root.0.join("bom"), "\u{feff}first\nold\nlast\n").unwrap();
        tools
            .apply_patch("*** Begin Patch\n*** Update File: bom\n@@\n-first\n+begin\n*** End Patch")
            .unwrap();
        assert_eq!(
            fs::read(root.0.join("bom")).unwrap(),
            b"\xEF\xBB\xBFbegin\nold\nlast\n"
        );
        tools
            .apply_patch("*** Begin Patch\n*** Update File: bom\n@@\n begin\n-old\n+new\n*** End Patch")
            .unwrap();
        assert_eq!(
            fs::read(root.0.join("bom")).unwrap(),
            b"\xEF\xBB\xBFbegin\nnew\nlast\n"
        );
        // A hunk copied from read_file carries the BOM on line 1; it still matches
        // and the file keeps exactly one BOM.
        fs::write(root.0.join("bom2"), "\u{feff}first\nold\n").unwrap();
        tools
            .apply_patch("*** Begin Patch\n*** Update File: bom2\n@@\n-\u{feff}first\n+begin\n*** End Patch")
            .unwrap();
        assert_eq!(
            fs::read(root.0.join("bom2")).unwrap(),
            b"\xEF\xBB\xBFbegin\nold\n"
        );
    }

    #[test]
    fn fs_p1_048_return_literal_bom_line_two_patch() {
        let root = Root::new();
        let tools = root.tools();
        fs::write(root.0.join("literal"), "\u{feff}header\n\u{feff}needle\nneedle\n").unwrap();
        tools
            .apply_patch("*** Begin Patch\n*** Update File: literal\n@@\n-\u{feff}needle\n+\u{feff}found\n*** End Patch")
            .unwrap();
        assert_eq!(
            fs::read(root.0.join("literal")).unwrap(),
            b"\xEF\xBB\xBFheader\n\xEF\xBB\xBFfound\nneedle\n"
        );
        fs::write(root.0.join("insert"), "\u{feff}header\nsecond\nthird\n").unwrap();
        tools
            .apply_patch("*** Begin Patch\n*** Update File: insert\n@@\n header\n-second\n+\u{feff}second\n third\n*** End Patch")
            .unwrap();
        assert_eq!(
            fs::read(root.0.join("insert")).unwrap(),
            b"\xEF\xBB\xBFheader\n\xEF\xBB\xBFsecond\nthird\n"
        );
    }

    #[test]
    fn fs_p1_048_return_patch_ambiguity() {
        let root = Root::new();
        let tools = root.tools();
        let path = root.0.join("ambiguous");
        let original = "\u{feff}needle\n\u{feff}needle\n";
        fs::write(&path, original).unwrap();
        let error = tools
            .apply_patch("*** Begin Patch\n*** Update File: ambiguous\n@@\n-\u{feff}needle\n+changed\n*** End Patch")
            .unwrap_err()
            .to_string();
        assert!(error.contains("ambiguous"), "{error}");
        assert!(error.contains("context"), "{error}");
        assert_eq!(fs::read_to_string(&path).unwrap(), original);
        // Context line 1 disambiguates the literal second line.
        tools
            .apply_patch("*** Begin Patch\n*** Update File: ambiguous\n@@\n needle\n-\u{feff}needle\n+\u{feff}second\n*** End Patch")
            .unwrap();
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "\u{feff}needle\n\u{feff}second\n"
        );
    }

    #[test]
    fn fs_p1_048_return_patch_positions() {
        let root = Root::new();
        let tools = root.tools();
        let path = root.0.join("positions");
        fs::write(&path, "\u{feff}header\nneedle\n").unwrap();
        tools
            .apply_patch("*** Begin Patch\n*** Update File: positions\n@@\n-header\n+title\n@@\n-needle\n+\u{feff}literal\n*** End Patch")
            .unwrap();
        assert_eq!(
            fs::read(&path).unwrap(),
            b"\xEF\xBB\xBFtitle\n\xEF\xBB\xBFliteral\n"
        );
        let append = root.0.join("append");
        fs::write(&append, "\u{feff}header\n").unwrap();
        tools
            .apply_patch("*** Begin Patch\n*** Update File: append\n@@\n-header\n+title\n@@\n+\u{feff}appended\n*** End Patch")
            .unwrap();
        assert_eq!(
            fs::read(&append).unwrap(),
            b"\xEF\xBB\xBFtitle\n\xEF\xBB\xBFappended\n"
        );
    }

    #[test]
    fn fs_p1_048_return_delete_header_context_bom() {
        let root = Root::new();
        let tools = root.tools();
        let path = root.0.join("delete-context");
        fs::write(&path, "\u{feff}header\n\u{feff}keep\n").unwrap();
        tools
            .apply_patch("*** Begin Patch\n*** Update File: delete-context\n@@\n-header\n \u{feff}keep\n*** End Patch")
            .unwrap();
        assert_eq!(
            fs::read(&path).unwrap(),
            b"\xEF\xBB\xBF\xEF\xBB\xBFkeep\n"
        );
    }

    #[test]
    fn fs_p1_048_return_patch_ambiguity_line3() {
        let root = Root::new();
        let tools = root.tools();
        let path = root.0.join("ambiguous-line3");
        let original = "\u{feff}needle\nneedle\n\u{feff}needle\n";
        fs::write(&path, original).unwrap();
        let error = tools
            .apply_patch("*** Begin Patch\n*** Update File: ambiguous-line3\n@@\n-\u{feff}needle\n+changed\n*** End Patch")
            .unwrap_err()
            .to_string();
        assert!(error.contains("ambiguous"), "{error}");
        assert!(error.contains("context"), "{error}");
        assert_eq!(fs::read_to_string(&path).unwrap(), original);
    }

    #[test]
    fn fs_p1_048_return_patch_tolerant_first_line_bom() {
        let root = Root::new();
        let tools = root.tools();
        let path = root.0.join("tolerant-bom");
        fs::write(&path, "\u{feff}a  b\na  b\n").unwrap();
        tools
            .apply_patch("*** Begin Patch\n*** Update File: tolerant-bom\n@@\n-\u{feff}a b\n+\u{feff}a b!\n*** End Patch")
            .unwrap();
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "\u{feff}a b!\na  b\n"
        );
    }

    #[test]
    fn fs_p1_048_return_patch_multiple_tolerant_literal_bom() {
        let root = Root::new();
        let tools = root.tools();
        let path = root.0.join("multiple-tolerant");
        let original = "\u{feff}a  b\n\u{feff}a   b\n\u{feff}a    b\n";
        fs::write(&path, original).unwrap();
        let patch = "*** Begin Patch\n*** Update File: multiple-tolerant\n@@\n-\u{feff}a b\n+\u{feff}a b!\n*** End Patch";
        let error = tools.apply_patch(patch).unwrap_err().to_string();
        assert!(error.contains("ambiguous"), "{error}");
        assert!(error.contains("context"), "{error}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
        // Without literal U+FEFF alternatives, the copied BOM still matches line 1.
        fs::write(&path, "\u{feff}a  b\nother\n").unwrap();
        tools.apply_patch(patch).unwrap();
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "\u{feff}a b!\nother\n"
        );
    }

    #[test]
    fn fs_p1_048_return_patch_addition_before_context_bom() {
        let root = Root::new();
        let tools = root.tools();
        let path = root.0.join("addition-context");
        let original = "\u{feff}first\n\u{feff}first\n";
        fs::write(&path, original).unwrap();
        let ambiguous = "*** Begin Patch\n*** Update File: addition-context\n@@\n+new\n \u{feff}first\n*** End Patch";
        let error = tools.apply_patch(ambiguous).unwrap_err().to_string();
        assert!(error.contains("ambiguous"), "{error}");
        assert!(error.contains("context"), "{error}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
        // Ordinary context after an addition is inserted before line 1.
        fs::write(&path, "\u{feff}first\nsecond\n").unwrap();
        tools
            .apply_patch("*** Begin Patch\n*** Update File: addition-context\n@@\n+new\n first\n*** End Patch")
            .unwrap();
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "\u{feff}new\nfirst\nsecond\n"
        );
        // A copied BOM on the first old line is found after leading additions too.
        fs::write(&path, "\u{feff}first\nsecond\n").unwrap();
        tools
            .apply_patch(ambiguous)
            .unwrap();
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "\u{feff}new\nfirst\nsecond\n"
        );
    }

    #[test]
    fn validation_leaves_no_files_or_directories() {
        let root = Root::new();
        fs::write(root.0.join("a"), "same\nsame\n").unwrap();
        let tools = root.tools();
        for bad in [
            "*** Delete File: missing",
            "*** Add File: a\n+overwrite",
            "*** Update File: a\n@@\n-same\n+x",
            "*** Update File: a\n@@\n-other\n+x",
            "*** Add File: bad\nmissing plus",
            "*** Delete File: a\n*** Delete File: a",
            "*** Add File: ../x",
            "*** Add File: @extra/x",
            "*** Delete File: /x",
            "*** Add File: C:/x",
            "*** Add File: ..\\x",
            "*** Add File: sub",
        ] {
            let patch = format!("*** Begin Patch\n*** Add File: sub/new\n+x\n{bad}\n*** End Patch");
            assert!(tools.apply_patch(&patch).is_err(), "{patch}");
            assert_eq!(fs::read(root.0.join("a")).unwrap(), b"same\nsame\n");
            assert_eq!(fs::read_dir(&root.0).unwrap().count(), 1);
        }
    }

    #[test]
    fn late_conflict_rolls_back_add_update_and_delete() {
        let root = Root::new();
        let tools = root.tools();
        fs::write(root.0.join("a"), "first\nold\nlast\n").unwrap();
        fs::write(root.0.join("b"), "obsolete").unwrap();
        fs::create_dir(root.0.join("nested")).unwrap();
        let patch = PATCH.replace(
            "*** End Patch",
            "*** Add File: conflict\n+ours\n*** End Patch",
        );
        let changes = tools.plan_patch(&patch).unwrap();
        fs::write(root.0.join("conflict"), "theirs").unwrap();
        let error = tools.install(&changes, &mut Vec::new()).unwrap_err();
        assert!(error.to_string().contains("file changed during patch"));
        assert_eq!(fs::read(root.0.join("a")).unwrap(), b"first\nold\nlast\n");
        assert_eq!(fs::read(root.0.join("b")).unwrap(), b"obsolete");
        assert_eq!(fs::read(root.0.join("conflict")).unwrap(), b"theirs");
        assert_eq!(fs::read_dir(root.0.join("nested")).unwrap().count(), 0);
        assert_eq!(fs::read_dir(&root.0).unwrap().count(), 4);
    }

    #[test]
    fn injected_publish_failure_rolls_back_and_drops_staging() {
        let root = Root::new();
        fs::write(root.0.join("a"), "old a\n").unwrap();
        let patch = "*** Begin Patch\n*** Update File: a\n@@\n-old a\n+new a\n*** Add File: b\n+new b\n*** End Patch";
        let changes = root.tools().plan_patch(patch).unwrap();
        let error = root
            .tools()
            .install_with(&changes, &mut Vec::new(), |index| {
                if index == 1 {
                    Err("injected publish failure".into())
                } else {
                    Ok(())
                }
            })
            .unwrap_err();
        assert!(error.to_string().contains("injected publish failure"));
        assert_eq!(fs::read(root.0.join("a")).unwrap(), b"old a\n");
        assert!(!root.0.join("b").exists());
        assert_eq!(fs::read_dir(&root.0).unwrap().count(), 1);
    }

    #[test]
    fn failed_rollback_retains_owned_backup_with_exact_bytes() {
        let root = Root::new();
        fs::write(root.0.join("a"), "old a\n").unwrap();
        let patch = "*** Begin Patch\n*** Update File: a\n@@\n-old a\n+new a\n*** Add File: b\n+new b\n*** End Patch";
        let changes = root.tools().plan_patch(patch).unwrap();
        let error = root
            .tools()
            .install_with(&changes, &mut Vec::new(), |index| {
                if index == 1 {
                    fs::write(root.0.join("a"), "raced\n").unwrap();
                    Err("injected publish failure".into())
                } else {
                    Ok(())
                }
            })
            .unwrap_err();
        let message = error.to_string();
        assert!(message.contains("rollback failed for a"), "{message}");
        assert!(message.contains("backup retained as"), "{message}");
        assert_eq!(fs::read(root.0.join("a")).unwrap(), b"raced\n");
        assert!(!root.0.join("b").exists());
        let backup = message.rsplit("backup retained as ").next().unwrap();
        assert_eq!(fs::read(root.0.join(backup)).unwrap(), b"old a\n");
        assert_eq!(fs::read_dir(&root.0).unwrap().count(), 2);
    }

    #[test]
    fn rejects_links() {
        let root = Root::new();
        let outside = Root::new();
        let file = outside.0.join("data");
        fs::write(&file, "secret").unwrap();
        fs::hard_link(&file, root.0.join("hard")).unwrap();
        let tools = root.tools();
        assert!(
            tools
                .apply_patch("*** Begin Patch\n*** Delete File: hard\n*** End Patch")
                .is_err()
        );
        assert!(root.0.join("hard").exists());
        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            symlink(&outside.0, root.0.join("link")).unwrap();
            symlink(&file, root.0.join("soft")).unwrap();
            assert!(
                tools
                    .apply_patch("*** Begin Patch\n*** Delete File: soft\n*** End Patch")
                    .is_err()
            );
            assert!(
                tools
                    .apply_patch("*** Begin Patch\n*** Add File: link/new\n+x\n*** End Patch")
                    .is_err()
            );
            assert!(!outside.0.join("new").exists());
        }
        assert_eq!(fs::read(file).unwrap(), b"secret");
    }

    #[test]
    fn failed_hunk_quotes_the_closest_passages() {
        let root = Root::new();
        let path = root.0.join("a");
        let original = "fn main() {\n    run(1);\n    finish();\n}\n";
        fs::write(&path, original).unwrap();
        let tools = root.tools();
        // `run(2);` is not in the file; `finish();` is, right below the line that nearly matches.
        let error = tools
            .apply_patch("*** Begin Patch\n*** Update File: a\n@@\n     run(2);\n     finish();\n+    extra();\n*** End Patch")
            .unwrap_err()
            .to_string();
        assert!(error.contains("a: hunk context not found"), "{error}");
        assert!(error.contains("closest passages"), "{error}");
        assert!(error.contains("candidate 1: lines 2-3"), "{error}");
        assert!(error.contains("1: fn main() {"), "{error}");
        assert!(error.contains("2:     run(1);"), "{error}");
        assert!(error.contains("4: }"), "{error}");
        assert!(error.contains("differs: line 2 is \"run(1);\" in the file"), "{error}");
        assert!(error.len() <= 2048, "{} bytes: {error}", error.len());
        assert_eq!(fs::read_to_string(&path).unwrap(), original);
        // A hunk of blank lines has nothing to compare against and fails plainly.
        let error = tools
            .apply_patch("*** Begin Patch\n*** Update File: a\n@@\n-\n+x\n*** End Patch")
            .unwrap_err()
            .to_string();
        assert_eq!(error, "a: hunk context not found");
        assert_eq!(fs::read_to_string(&path).unwrap(), original);
    }

    #[test]
    fn hunk_matching_tolerates_whitespace_when_unique() {
        let root = Root::new();
        let path = root.0.join("a");
        fs::write(
            &path,
            "impl A {\n    fn one(&self) {\n        self.two();\n    }\n}\n",
        )
        .unwrap();
        let tools = root.tools();
        // The context lines carry two-space indentation where the file has four.
        let message = tools
            .apply_patch(
                "*** Begin Patch\n*** Update File: a\n@@\n   fn one(&self) {\n     self.two();\n+    self.three();\n   }\n }\n*** End Patch",
            )
            .unwrap();
        assert!(message.contains("Patch applied to 1 file(s)."), "{message}");
        assert!(message.contains("已按空白容错匹配"), "{message}");
        assert!(message.contains(": a"), "{message}");
        // Context keeps the file's whitespace and the added line takes its indentation.
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "impl A {\n    fn one(&self) {\n        self.two();\n      self.three();\n    }\n}\n"
        );
        // Whitespace tolerance is not a license to pick one of two places.
        let ambiguous = root.0.join("b");
        fs::write(&ambiguous, "a {\n    x();\n}\nb {\n\tx();\n}\n").unwrap();
        let error = tools
            .apply_patch("*** Begin Patch\n*** Update File: b\n@@\n   x();\n+  y();\n }\n*** End Patch")
            .unwrap_err()
            .to_string();
        assert!(error.contains("b: hunk context not found"), "{error}");
        assert!(error.contains("candidate 1: lines 2-3"), "{error}");
        assert!(error.contains("candidate 2: lines 5-6"), "{error}");
        assert!(error.contains("indentation"), "{error}");
        assert_eq!(
            fs::read_to_string(&ambiguous).unwrap(),
            "a {\n    x();\n}\nb {\n\tx();\n}\n"
        );
    }

    #[test]
    fn ambiguous_hunk_names_the_matching_lines() {
        let root = Root::new();
        let path = root.0.join("b");
        fs::write(&path, "a\nx\nb\nx\nc\n").unwrap();
        let error = root
            .tools()
            .apply_patch("*** Begin Patch\n*** Update File: b\n@@\n x\n+y\n*** End Patch")
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("b: ambiguous hunk context: matches line 2, line 4"),
            "{error}"
        );
        assert_eq!(fs::read_to_string(&path).unwrap(), "a\nx\nb\nx\nc\n");
    }

    #[test]
    fn tolerant_hunk_keeps_the_context_that_follows_a_removed_line() {
        // Hunks written with other whitespace than the file holds, so the tolerant match
        // applies them. A removed line still takes up one line of the match: it must not
        // come back, and the context after it must keep its own line of the file.
        for (file, hunk, expected) in [
            // A replacement; the closing brace after it survives.
            (
                "fn main() {\n    run(1);\n    finish();\n}\n",
                "@@\n   run(1);\n-  finish();\n+  done();\n }\n",
                "fn main() {\n    run(1);\n    done();\n}\n",
            ),
            // A deletion alone.
            (
                "fn main() {\n    run(1);\n    finish();\n}\n",
                "@@\n   run(1);\n-  finish();\n }\n",
                "fn main() {\n    run(1);\n}\n",
            ),
            // The removed line comes first.
            (
                "a {\n    x();\n    y();\n}\n",
                "@@\n-  x();\n+  z();\n   y();\n }\n",
                "a {\n    z();\n    y();\n}\n",
            ),
            // Several removed lines in a row.
            (
                "a {\n    keep();\n    drop1();\n    drop2();\n}\n",
                "@@\n   keep();\n-  drop1();\n-  drop2();\n+  added();\n }\n",
                "a {\n    keep();\n    added();\n}\n",
            ),
            // Removed lines separated by context.
            (
                "a {\n    a();\n    b();\n    c();\n    d();\n    e();\n}\n",
                "@@\n   a();\n-  b();\n   c();\n-  d();\n   e();\n }\n",
                "a {\n    a();\n    c();\n    e();\n}\n",
            ),
            // A method body; the brace closing the outer block survives. The added line
            // takes the indentation shift the tolerant match gives added lines.
            (
                "impl A {\n    fn one(&self) {\n        self.two();\n    }\n}\n",
                "@@\n   fn one(&self) {\n-    self.two();\n+    self.three();\n   }\n }\n",
                "impl A {\n    fn one(&self) {\n      self.three();\n    }\n}\n",
            ),
            // CRLF line endings.
            (
                "fn main() {\r\n    run(1);\r\n    finish();\r\n}\r\n",
                "@@\n   run(1);\n-  finish();\n+  done();\n }\n",
                "fn main() {\r\n    run(1);\r\n    done();\r\n}\r\n",
            ),
            // The context after the removed line keeps the file's tabs.
            (
                "a {\n\tx();\n\told();\n\ty();\n}\n",
                "@@\n   x();\n-  old();\n+  new();\n   y();\n }\n",
                "a {\n\tx();\n\tnew();\n\ty();\n}\n",
            ),
            // A match in the middle of the file; all else stays as it was.
            (
                "use x;\n\nfn a() {\n    one();\n    two();\n}\n\nfn b() {\n    three();\n}\n",
                "@@\n   one();\n-  two();\n }\n",
                "use x;\n\nfn a() {\n    one();\n}\n\nfn b() {\n    three();\n}\n",
            ),
        ] {
            let hunks = hunk.lines().collect::<Vec<_>>();
            let (got, tolerant) = update(file, &hunks).unwrap_or_else(|e| panic!("{hunk}: {e}"));
            assert!(tolerant, "{hunk}");
            assert_eq!(got, expected, "{hunk}");
        }
    }

    #[test]
    fn tolerant_removal_leaves_the_file_whole_and_still_reports_the_match() {
        let root = Root::new();
        let tools = root.tools();
        let path = root.0.join("a");
        fs::write(&path, "fn main() {\n    run(1);\n    finish();\n}\n").unwrap();
        let message = tools
            .apply_patch(
                "*** Begin Patch\n*** Update File: a\n@@\n   run(1);\n-  finish();\n+  done();\n }\n*** End Patch",
            )
            .unwrap();
        assert!(message.contains("Patch applied to 1 file(s)."), "{message}");
        assert!(message.contains("已按空白容错匹配"), "{message}");
        assert!(message.contains(": a"), "{message}");
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "fn main() {\n    run(1);\n    done();\n}\n"
        );
        // The hunk after a tolerant one is matched below it, against the untouched tail.
        fs::write(
            &path,
            "fn a() {\n    run(1);\n    finish();\n}\n\nfn b() {\n    run(2);\n}\n",
        )
        .unwrap();
        let message = tools
            .apply_patch(
                "*** Begin Patch\n*** Update File: a\n@@\n   run(1);\n-  finish();\n+  done();\n }\n@@\n     run(2);\n+    later();\n }\n*** End Patch",
            )
            .unwrap();
        assert!(message.contains("已按空白容错匹配"), "{message}");
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "fn a() {\n    run(1);\n    done();\n}\n\nfn b() {\n    run(2);\n    later();\n}\n"
        );
    }

    #[test]
    fn tri32_trailing_blank_line_survives_without_a_final_newline() {
        // (file, hunk, expected)
        for (file, hunk, expected) in [
            // The reported case: the blank line before the removed last line stays.
            ("a\n\nb", "@@\n-b", "a\n\n"),
            ("a\r\n\r\nb", "@@\n-b", "a\r\n\r\n"),
            ("a\n\n\n\nb", "@@\n-b", "a\n\n\n\n"),
            // Deleting everything leaves an empty file, with or without a final newline.
            ("a\n\nb", "@@\n-a\n-\n-b", ""),
            ("a\n\nb\n", "@@\n-a\n-\n-b", ""),
            // A non-empty last line keeps the file's missing final newline.
            ("a\n\nb", "@@\n-\n-b", "a"),
            // A file with a final newline keeps exactly one after its blank line.
            ("a\n\nb\n", "@@\n-b", "a\n\n"),
        ] {
            let hunks = hunk.lines().collect::<Vec<_>>();
            let (got, _) = update(file, &hunks).unwrap_or_else(|e| panic!("{hunk:?}: {e}"));
            assert_eq!(got, expected, "{hunk:?}");
        }
        let root = Root::new();
        let path = root.0.join("a");
        fs::write(&path, "a\n\nb").unwrap();
        root.tools()
            .apply_patch("*** Begin Patch\n*** Update File: a\n@@\n-b\n*** End Patch")
            .unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "a\n\n");
    }

    #[test]
    fn fs_p2_g4_c01_2_no_cross_line_match() {
        // A one-line target never matches across a line break, so the whitespace-tolerant
        // path cannot join two lines of the file into one replacement.
        assert!(whitespace_tolerant_match("fn a() { return x; }", "fn a() { return x; }", "").is_some());
        assert!(
            whitespace_tolerant_match("fn a() {\n    return x;\n}", "fn a() { return x; }", "").is_none(),
            "a single-line target must not span lines"
        );
        assert!(
            whitespace_tolerant_match("let a = 1; let b = 2;", "let a = 1;\nlet b = 2;", "").is_none(),
            "a two-line target must not collapse onto one"
        );
        assert!(
            whitespace_tolerant_match("let a = 1;\r\n    let b = 2;", "let a = 1;\nlet b = 2;", "").is_some(),
            "CRLF against LF is still whitespace"
        );
        assert!(
            whitespace_tolerant_match("fn a() {\n    return x;\n}", "fn a() {\n    return x;\n}", "").is_some(),
            "a multi-line target still matches the same lines"
        );
        // Through the tool: the only tolerant spellings sit on two different lines each.
        let root = Root::new();
        let tools = root.tools();
        let path = root.0.join("cross");
        fs::write(&path, "fn a() {\n    x();\n}\nfn b() {\n    x();\n}\n").unwrap();
        let error = tools
            .apply_patch("*** Begin Patch\n*** Update File: cross\n@@\n-fn a() { x(); }\n+fn a() {}\n*** End Patch")
            .unwrap_err()
            .to_string();
        assert!(!error.contains("found 0 times"), "{error}");
        assert_eq!(fs::read_to_string(&path).unwrap(), "fn a() {\n    x();\n}\nfn b() {\n    x();\n}\n");
    }

    #[test]
    fn fs_p2_g4_c01_3_backslash_patch_paths() {
        let root = Root::new();
        let tools = root.tools();
        // A model writing Windows separators is told the forward-slash spelling, and
        // no file literally named with a backslash appears.
        let error = tools
            .apply_patch("*** Begin Patch\n*** Add File: src\\win.rs\n+fn main() {}\n*** End Patch")
            .unwrap_err()
            .to_string();
        assert!(error.contains(r#"write "src/win.rs""#), "{error}");
        assert!(!root.0.join("src").join("win.rs").exists());
        assert!(!root.0.join(r"src\win.rs").exists());
        // A backslash path that would leave the workspace or name a drive is refused as
        // invalid, never rewritten into something that resolves elsewhere.
        for bad in [r"..\escape", r"C:\windows\system32\evil.dll", r"\\server\share\x", r"dir\\x", r"dir\.\x"] {
            let error = tools
                .apply_patch(&format!("*** Begin Patch\n*** Add File: {bad}\n+x\n*** End Patch"))
                .unwrap_err()
                .to_string();
            assert!(error.contains("invalid") || error.contains("backslashes"), "{bad}: {error}");
        }
        assert_eq!(fs::read_dir(&root.0).unwrap().count(), 0, "nothing was created");
        // Backslashes in the hunk body are content and stay as written.
        let path = root.0.join("code.rs");
        fs::write(&path, "let re = \"a\\\\d\";\n").unwrap();
        tools
            .apply_patch("*** Begin Patch\n*** Update File: code.rs\n@@\n-let re = \"a\\\\d\";\n+let re = \"b\\\\d\";\n*** End Patch")
            .unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "let re = \"b\\\\d\";\n");
        assert_eq!(
            Tools::patch_targets("*** Begin Patch\n*** Add File: src\\win.rs\n+x\n*** End Patch").collect::<Vec<_>>(),
            [r"src\win.rs"],
            "the permission check sees the path as written"
        );
    }

#[test]
fn patch_fold_preserves_blank_lines() {
    let root = Root::new();
    fs::write(root.0.join("a"), "one\n\ntwo\n").unwrap();
    // A hunk whose context lost the blank line must not match: applying it would
    // swallow the blank line the file still has.
    let swallowed = "*** Begin Patch\n*** Update File: a\n@@\n one\n-two\n+2\n*** End Patch\n";
    let error = root.tools().apply_patch(swallowed).unwrap_err();
    assert!(error.to_string().contains("hunk context not found"), "{error}");
    assert_eq!(fs::read_to_string(root.0.join("a")).unwrap(), "one\n\ntwo\n");
    // Indentation and spacing differences are still forgiven; the blank line is kept.
    let kept = "*** Begin Patch\n*** Update File: a\n@@\n   one\n \n two\n+three\n*** End Patch\n";
    root.tools().apply_patch(kept).unwrap();
    assert_eq!(fs::read_to_string(root.0.join("a")).unwrap(), "one\n\ntwo\nthree\n");
}

#[cfg(unix)]
#[test]
fn cow_hardlink_write_preserves_original_inode() {
    // A workspace file with other names is replaced, never rewritten in place: the
    // other names keep their bytes and their inode, the write is a copy-on-write.
    let base = std::env::temp_dir().join(format!("lyon-cow-{}-{}", std::process::id(), platform::serial()));
    std::fs::create_dir_all(&base).unwrap();
    let dir = platform::create_absolute_dir(&base).unwrap();
    dir.write("a", b"one\n", None).unwrap();
    std::fs::hard_link(base.join("a"), base.join("b")).unwrap();
    let inode = |path: &std::path::Path| std::os::unix::fs::MetadataExt::ino(&std::fs::metadata(path).unwrap());
    let before = inode(&base.join("b"));
    dir.write("a", b"two\n", None).unwrap();
    assert_eq!(std::fs::read_to_string(base.join("a")).unwrap(), "two\n");
    assert_eq!(std::fs::read_to_string(base.join("b")).unwrap(), "one\n");
    assert_eq!(inode(&base.join("b")), before);
    assert_ne!(inode(&base.join("a")), before);
    let _ = std::fs::remove_dir_all(&base);
}
