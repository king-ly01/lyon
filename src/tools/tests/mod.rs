use super::*;
use crate::platform::{atomic_config, config_lock, open_absolute, open_absolute_dir};
use std::{
    os::unix::fs::{PermissionsExt, symlink},
    path::PathBuf,
    time::Instant,
};

struct Root(std::path::PathBuf);
impl Root {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!(
            "lyon-tools-test-{}-{}",
            std::process::id(),
            platform::serial()
        ));
        std::fs::create_dir(&path).unwrap();
        Self(path)
    }
    fn tools(&self, write: bool, shell: bool) -> Tools {
        Tools::new(&self.0, write, shell).unwrap()
    }
}
impl Drop for Root {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}
#[tokio::test]
async fn multimodal_odf_shared_strings_and_frames() -> crate::Result<()> {
    use std::process::Command;
    let root = Root::new();
    let tools = root.tools(false, false);
    let package = |path: &str, parts: &[(&str, &str)]| -> crate::Result<()> {
        let mut zip = zip::ZipWriter::new(File::create(root.0.join(path))?);
        for (name, xml) in parts {
            zip.start_file(*name, zip::write::FileOptions::default())?;
            std::io::Write::write_all(&mut zip, xml.as_bytes())?;
        }
        zip.finish()?;
        Ok(())
    };
    for (path, kind) in [
        ("example.odt", "text"),
        ("example.ods", "spreadsheet"),
        ("example.odp", "presentation"),
    ] {
        let mimetype = format!("application/vnd.oasis.opendocument.{kind}");
        package(
            path,
            &[
                ("mimetype", mimetype.as_str()),
                (
                    "content.xml",
                    "<office:document-content><office:body><text:h>标题</text:h><text:p>A &amp; B</text:p><table:table><table:table-row><table:table-cell><text:p>42</text:p></table:table-cell></table:table-row></table:table></office:body></office:document-content>",
                ),
            ],
        )?;
        let data = call(&tools, "read_file", json!({"path":path})).await?;
        assert!(data.contains("标题") && data.contains("A & B") && data.contains("| 42 |"));
    }
    package(
        "r.xlsx",
        &[
            (
                "[Content_Types].xml",
                "<Types><Override PartName='/xl/workbook.xml' ContentType='application/vnd.openxmlformats-officedocument.spreadsheetml.sheet.main+xml'/></Types>",
            ),
            (
                "_rels/.rels",
                "<Relationships><Relationship Id='rId1' Type='http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument' Target='xl/workbook.xml'/></Relationships>",
            ),
            (
                "xl/workbook.xml",
                "<workbook><sheets><sheet name='Budget' r:id='rId2'/></sheets></workbook>",
            ),
            (
                "xl/_rels/workbook.xml.rels",
                "<Relationships><Relationship Id='rId2' Type='http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet' Target='worksheets/sheet7.xml'/></Relationships>",
            ),
            (
                "xl/sharedStrings.xml",
                "<sst><si><r><t>Tea</t></r><r><t>m</t></r></si></sst>",
            ),
            (
                "xl/worksheets/sheet7.xml",
                "<worksheet><sheetData><row><c r='A1' t='s'><v>0</v></c><c r='B1'><f>2+2</f><v>4</v></c></row></sheetData></worksheet>",
            ),
        ],
    )?;
    let data = call(
        &tools,
        "read_file",
        json!({"path":"r.xlsx","content_layers":["data"]}),
    )
    .await?;
    assert!(data.contains("A1: Team") && data.contains("B1: 4") && !data.contains("2+2"));
    if ["ffmpeg", "ffprobe"]
        .iter()
        .any(|cmd| Command::new(cmd).arg("-version").output().is_err())
    {
        return Ok(());
    }
    let status = Command::new("ffmpeg")
        .current_dir(&root.0)
        .args([
            "-loglevel",
            "error",
            "-f",
            "lavfi",
            "-i",
            "color=blue:size=96x64:duration=1",
            "-an",
            "-vcodec",
            "mpeg4",
            "-movflags",
            "+faststart",
            "video.mp4",
        ])
        .status()?;
    assert!(status.success());
    let (info, images) = tools
        .media_call("read_file", &json!({"path":"video.mp4","frames":1}))?
        .unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&info)?["streams"][0]["width"],
        96
    );
    assert_eq!(images.len(), 1);
    assert!(images[0].starts_with("data:image/png;base64,iVBOR"));
    Ok(())
}

#[tokio::test]
async fn office_create_multimodal_roundtrip_and_recalculation() -> crate::Result<()> {
    use std::process::Command;
    let root = Root::new();
    let tools = root.tools(true, false);
    let table = json!({"headers":["Name","Units"],"rows":[["R&D",42]]});
    let doc = json!({"path":"a.docx","format":"docx","title":"Report","sections":[{"type":"heading","level":2,"text":"Overview"},{"paragraph":"A < B"},{"bullets":["first"]},{"table":table},{"callout":"Important"}]});
    let xls = json!({"path":"b.xlsx","format":"xlsx","sheets":[{"name":"Expenses","rows":[["Item","Price","Units","Total"],["Alpha",2,3,"=B2*C2"],["Beta",3,5,"=B3*C3"],["Gamma",7,8,"=B4*C4"],[true,null,null,"=SUM(D2:D4)"]]},{"name":"Copy","rows":[["=Expenses!D5"]]}]});
    let ppt = json!({"path":"c.pptx","format":"pptx","slides":[{"title":"Overview","subtitle":"Quarterly","bullets":["Alpha"],"table":table,"notes":"private summary"},{"title":"Conclusion","notes":"next steps"}]});
    assert!(
        call(&root.tools(false, false), "office_create", doc.clone())
            .await
            .is_err()
    );
    let mut bad = doc.clone();
    bad["path"] = json!("../escape.docx");
    assert!(call(&tools, "office_create", bad).await.is_err());
    symlink("..", root.0.join("link"))?;
    bad = doc.clone();
    bad["path"] = json!("link/escape.docx");
    assert!(call(&tools, "office_create", bad).await.is_err());
    let external = ["soffice", "pdftotext"]
        .iter()
        .all(|c| Command::new(c).arg("--version").output().is_ok());
    for (args, expected, pdf, check) in [
        (
            doc,
            vec!["## Overview", "- first", "| R&D | 42 |", "A < B"],
            "a.pdf",
            "Overview",
        ),
        (
            xls,
            vec!["=SUM(D2:D4)", "=Expenses!D5", "A5: TRUE"],
            "b.pdf",
            "77",
        ),
        (
            ppt,
            vec![
                "# Overview",
                "private summary",
                "| R&D | 42 |",
                "next steps",
            ],
            "c.pdf",
            "Overview",
        ),
    ] {
        let path = args["path"].as_str().unwrap();
        let start = Instant::now();
        for _ in 0..100 {
            std::hint::black_box(office_write::create(&args)?);
        }
        eprintln!("OOXML {path}: {:?} mean (100 runs)", start.elapsed() / 100);
        let start = Instant::now();
        call(&tools, "office_create", args.clone()).await?;
        eprintln!("office_create {path}: {:?}", start.elapsed());
        let read = call(
            &tools,
            "read_file",
            json!({"path":path,"content_layers":["data","formulas"]}),
        )
        .await?;
        for text in expected {
            assert!(read.contains(text), "{read}");
        }
        if !external {
            continue;
        }
        if path.ends_with(".xlsx")
            && cfg!(target_os = "linux")
            && !Path::new("/usr/lib/libreoffice/program/libsclo.so").exists()
        {
            continue;
        }
        let output = Command::new("soffice")
            .current_dir(&root.0)
            .arg(format!(
                "-env:UserInstallation=file://{}/office",
                root.0.display()
            ))
            .args(["--headless", "--convert-to", "pdf", path])
            .output()?;
        // Reopen the produced package independently of our own reader: a valid ZIP
        // with its XML parts must exist even where LibreOffice is unavailable.
        {
            let mut z = zip::ZipArchive::new(std::fs::File::open(root.0.join(path))?)?;
            let main = match path.rsplit('.').next().unwrap() {
                "docx" => "word/document.xml",
                "xlsx" => "xl/worksheets/sheet1.xml",
                _ => "ppt/slides/slide1.xml",
            };
            let mut xml = String::new();
            std::io::Read::read_to_string(&mut z.by_name(main)?, &mut xml)?;
            assert!(xml.contains('<') && xml.contains("</"), "{main}: {xml}");
            if path.ends_with(".xlsx") {
                assert!(xml.contains("<f>SUM(D2:D4)</f>"), "{xml}");
            }
        }
        assert!(
            output.status.success() && root.0.join(pdf).is_file(),
            "{output:?}"
        );
        let body = call(
            &tools,
            "read_file",
            json!({"path":pdf,"content_layers":["page_text"]}),
        )
        .await?;
        eprintln!("{pdf}: {body}");
        assert!(body.contains(check), "{body}");
        if pdf == "b.pdf" {
            assert_eq!(
                body.split_whitespace().filter(|word| *word == "77").count(),
                2,
                "{body}"
            );
        }
        if Command::new("pdftoppm").arg("-v").output().is_err() {
            continue;
        }
        let (_,images)=tools.media_call("read_file",&json!({"path":pdf,"start_page":1,"end_page":1,"content_layers":["page_image"]}))?.unwrap();
        assert!(images[0].starts_with("data:image/png;base64,iVBOR"));
        if let Ok(dir) = std::env::var("LYON_TEST_OFFICE_ARTIFACTS") {
            std::fs::copy(root.0.join(pdf), PathBuf::from(dir).join(pdf))?;
        }
    }
    let range=call(&tools,"read_file",json!({"path":"b.xlsx","visible_cells":"D5:D5","sheet_index":1,"content_layers":["data","formulas"]})).await?;
    assert!(
        range.contains("D5: =SUM(D2:D4)")
            && !range.contains("A5:")
            && !range.contains("=Expenses")
    );
    Ok(())
}
async fn call(tools: &Tools, name: &str, args: Value) -> crate::Result<String> {
    tools.call(name, &args.to_string()).await
}

/// [LHE-P2-2] The cutoff follows the command's class, not one universal 30 s: a
/// build, test suite, render, install or container build gets room to finish, a
/// probe stays short, and the slowest segment of a pipeline decides. An explicit
/// `timeout_secs` always wins, bounded by `MAX_SHELL_TIMEOUT`.
#[test]
fn lhe_p2_2_shell_timeout_follows_the_command_class_and_an_explicit_value_wins() {
    let heavy = |command: &str| assert_eq!(shell_timeout_for(command, None), HEAVY_SHELL_TIMEOUT, "{command}");
    let short = |command: &str| assert_eq!(shell_timeout_for(command, None), SHELL_TIMEOUT, "{command}");
    for command in [
        "cargo test --bin lyon-rust",
        "cargo build --release",
        "/home/u/.cargo/bin/cargo check",
        "npm install",
        "pnpm run build",
        "yarn test",
        "bun x vitest run",
        "npx playwright test",
        "pytest -x tests/",
        "python3 -m pytest",
        "go test ./...",
        "go build ./...",
        "docker build -t app .",
        "docker compose up -d",
        "ffmpeg -i in.mp4 -vf scale=1280:-1 out.mp4",
        "blender -b scene.blend -o //render_ -a",
        "magick input.png -resize 50% output.png",
        "git clone https://example.com/repo.git",
        "git fetch --all",
        "pip install -r requirements.txt",
        "uv sync",
        "make",
        "cmake --build build",
        "xcodebuild -scheme App build",
        "cd app && cargo build && ./bin",
        "ls; npm run build",
        "echo start | docker run -i alpine",
        "CARGO_TARGET_DIR=target cargo.exe build",
        "env FOO=1 pytest tests",
        "FOO=bar; npm run build",
    ] {
        heavy(command);
    }
    for command in [
        "ls -la",
        "cat README.md",
        "echo hello && cat a.txt",
        "git status",
        "git commit -m x",
        "npm ls",
        "npm view left-pad version",
        "python3 script.py",
        "cargo.exe --version",
        "ls | grep foo",
        "",
    ] {
        short(command);
    }
    assert_eq!(shell_timeout_for("cargo build", Some(5)), Duration::from_secs(5), "an explicit timeout wins over the class default");
    assert_eq!(shell_timeout_for("ls", Some(200)), Duration::from_secs(200));
    assert_eq!(shell_timeout_for("ls", Some(10_000)), Duration::from_secs(MAX_SHELL_TIMEOUT), "never above the maximum");
    assert_eq!(HEAVY_SHELL_TIMEOUT.as_secs(), 120);
    assert!(HEAVY_SHELL_TIMEOUT.as_secs() <= MAX_SHELL_TIMEOUT);
    let root = Root::new();
    let tools = root.tools(false, true);
    let shell = tools.definitions().into_iter().find(|d| d["function"]["name"] == "shell").unwrap();
    let description = shell["function"]["description"].as_str().unwrap();
    assert!(description.contains("120") && description.contains("cargo") && description.contains("ffmpeg"), "{description}");
}

/// [LHE-P2-2] A real heavy-class command runs past the short default without being
/// cut, because its class gives it the longer cutoff; the same command with an
/// explicit short timeout is cut at that timeout.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn lhe_p2_2_heavy_command_survives_past_the_short_default_and_an_explicit_timeout_still_cuts() {
    let root = Root::new();
    let tools = root.tools(false, true);
    // The class is judged by the program name; a `cargo` that is only a sleep
    // keeps the heavy cutoff and finishes well after the 30 s short default
    // would have killed it. It runs only a few seconds: the point is the cutoff,
    // not the wait.
    std::fs::create_dir_all(root.0.join("bin")).unwrap();
    std::fs::write(root.0.join("bin/cargo"), "#!/bin/sh\nsleep 3\necho built\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(root.0.join("bin/cargo"), std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let fake = root.0.join("bin/cargo");
    let started = std::time::Instant::now();
    let result: Value = serde_json::from_str(
        &call(&tools, "shell", json!({"command": format!("{} build", fake.display())}))
            .await
            .unwrap(),
    )
    .unwrap();
    assert!(started.elapsed() >= Duration::from_secs(3), "the command was not cut short");
    assert_eq!(result["status"], 0, "{result}");
    assert!(result["stdout"].as_str().unwrap().contains("built"), "{result}");
    // An explicit short timeout still cuts the same command and reports the cutoff.
    let error = call(&tools, "shell", json!({"command": format!("{} build", fake.display()), "timeout_secs": 1}))
        .await
        .unwrap_err()
        .to_string();
    assert!(error.contains("timed out") || error.contains("timeout"), "{error}");
}

#[tokio::test]
async fn lnx_p2_4_non_utf8_osstr_paths() {
    use std::os::unix::ffi::OsStrExt;
    // A name that is not UTF-8 is listed percent-encoded, and that spelling
    // opens the same file; a literal `%` in a real name is still spelled apart.
    let root = Root::new();
    let bad = std::ffi::OsStr::from_bytes(b"bad\xff.txt");
    std::fs::write(root.0.join(bad), "hi").unwrap();
    std::fs::write(root.0.join("a%20b.txt"), "literal").unwrap();
    std::fs::create_dir(root.0.join("d%FF")).unwrap();
    let tools = root.tools(false, false);
    let listed = call(&tools, "list_dir", json!({ "path": "." })).await.unwrap();
    assert!(listed.contains("bad%FF.txt"), "{listed}");
    assert!(listed.contains("a%2520b.txt"), "{listed}");
    let read = call(&tools, "read_file", json!({ "path": "bad%FF.txt" })).await.unwrap();
    assert!(read.contains("hi"), "{read}");
    let read = call(&tools, "read_file", json!({ "path": "a%2520b.txt" })).await.unwrap();
    assert!(read.contains("literal"), "{read}");
    let mut entries = tools.root_entries().unwrap();
    entries.sort();
    assert_eq!(entries, [("a%2520b.txt".to_string(), false), ("bad%FF.txt".to_string(), false), ("d%25FF".to_string(), true)]);
    // The literal directory named `d%FF` opens as itself, never as a `d\xff` directory.
    let listed = call(&tools, "list_dir", json!({ "path": "d%25FF" })).await.unwrap();
    assert_eq!(listed, "[]", "{listed}");
    // The pure name codec is exercised on its own as well.
    assert_eq!(platform::printable_name(bad), "bad%FF.txt");
    assert_eq!(platform::printable_name(std::ffi::OsStr::new("plain.txt")), "plain.txt");
    assert_eq!(platform::printable_name(std::ffi::OsStr::new("100%")), "100%25");
    assert_eq!(platform::resolve_name(std::ffi::OsStr::new("bad%FF.txt")).as_bytes(), b"bad\xff.txt");
    assert_eq!(platform::resolve_name(std::ffi::OsStr::new("100%25")).as_bytes(), b"100%");
    assert_eq!(platform::resolve_name(std::ffi::OsStr::new("a%zz")).as_bytes(), b"a%zz");
    assert_eq!(platform::resolve_name(std::ffi::OsStr::new("a%2")).as_bytes(), b"a%2");
}

/// LNX-P2-4: through the real tools, a path component whose `%XX` spelling decodes
/// to a separator, a parent, or a NUL is refused, and never reaches the directory
/// that holds the workspace.
#[tokio::test]
async fn lnx_p2_4_decoded_separators_and_parents_cannot_escape() {
    let root = Root::new();
    let outside = root.0.with_file_name(format!(
        "lyon-tools-outside-{}-{}",
        std::process::id(),
        platform::serial()
    ));
    std::fs::create_dir_all(&outside).unwrap();
    struct Guard(std::path::PathBuf);
    impl Drop for Guard {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    let _guard = Guard(outside.clone());
    std::fs::write(outside.join("secret.txt"), "top secret").unwrap();
    std::fs::write(root.0.join("inside.txt"), "hello").unwrap();
    let tools = root.tools(true, false);
    let secret = outside.file_name().unwrap().to_string_lossy().into_owned();

    for path in [
        "..%2fsecret.txt".to_owned(),
        format!("..%2f{secret}%2fsecret.txt"),
        "..%2Fsecret.txt".to_owned(),
        "%2e%2e%2fsecret.txt".to_owned(),
        "..%2f".to_owned(),
        "%2e%2e".to_owned(),
        "inside.txt%00.txt".to_owned(),
        "inside.txt%00".to_owned(),
    ] {
        let read = call(&tools, "read_file", json!({ "path": path })).await;
        let err = read.err().unwrap_or_else(|| panic!("read of {path:?} succeeded"));
        assert!(!err.to_string().contains("top secret"), "{path:?}: {err}");
        let written = call(&tools, "write_file", json!({ "path": path, "content": "x" })).await;
        assert!(written.is_err(), "write of {path:?} succeeded");
        assert_eq!(std::fs::read_to_string(outside.join("secret.txt")).unwrap(), "top secret");
        assert!(!outside.join("x").exists() && !outside.join("inside.txt%00.txt").exists());
    }
    // A plain read still works.
    let read = call(&tools, "read_file", json!({ "path": "inside.txt" })).await.unwrap();
    assert!(read.contains("hello"), "{read}");
}
fn names(tools: &Tools) -> Vec<String> {
    tools
        .definitions()
        .iter()
        .map(|definition| definition["function"]["name"].as_str().unwrap().to_owned())
        .collect()
}
fn list(items: &[&str]) -> String {
    json!(items).to_string()
}

fn tree(root: &Root) {
    for dir in [
        "src/nested",
        "docs",
        ".git",
        "target/debug",
        "node_modules/m",
    ] {
        std::fs::create_dir_all(root.0.join(dir)).unwrap();
    }
    for (path, content) in [
        ("Cargo.toml", "[package]\n"),
        ("build.rs", "fn build() {}\n"),
        ("src/main.rs", "fn main() {}\nfn helper() {}\n"),
        ("src/lib.rs", "pub fn library() {}\n"),
        ("src/nested/util.rs", "fn util() {}\n"),
        ("src/notes.txt", "no functions here\n"),
        ("src/linked.rs", "fn linked() {}\n"),
        ("docs/readme.md", "# Readme\n"),
        (".git/config", "fn hidden()\n"),
        ("target/debug/bin", "fn built()\n"),
        ("node_modules/m/i.js", "fn js()\n"),
    ] {
        std::fs::write(root.0.join(path), content).unwrap();
    }
    std::fs::write(root.0.join("bin.dat"), b"fn\x00binary\n").unwrap();
    symlink("main.rs", root.0.join("src/link.rs")).unwrap();
    std::fs::hard_link(root.0.join("src/linked.rs"), root.0.join("hard.rs")).unwrap();
}

async fn find(tools: &Tools, pattern: &str) -> String {
    call(tools, "find_files", json!({"pattern": pattern}))
        .await
        .unwrap()
}

async fn grep(tools: &Tools, args: Value) -> String {
    call(tools, "grep_search", args).await.unwrap()
}

#[tokio::test]
#[ignore = "requires a launchable Chromium"]
async fn screenshot_requires_a_successful_nonempty_visual_resource() {
    let root = Root::new();
    let tools = root.tools(true, false);
    for (asset, status, size, expected) in [
        ("theme.css?name=x.png", 200, 300, false),
        ("font.woff2", 200, 300, false),
        ("scene.glb", 200, 0, false),
        ("scene.glb", 404, 300, false),
        ("tile.png", 0, 300, false),
        ("placeholder.png", 200, 300, false),
        ("tile.png?v=1", 200, 300, true),
        ("scene.glb", 200, 300, true),
    ] {
        let entries = json!([
            {"name":"base.css", "responseStatus":200, "decodedBodySize":80},
            {"name":asset, "responseStatus":status, "decodedBodySize":size}
        ]);
        tools.browser.eval(&format!("performance.getEntriesByType = () => {entries}; true"))
            .await.unwrap();
        let result = tools.browser_call(&json!({"action":"screenshot"})).await.unwrap();
        assert!(result.contains(&format!(" production={expected} sha256=")), "{asset}: {result}");
    }
}

#[tokio::test]
async fn permissions_are_independent_and_enforced() {
    let root = Root::new();
    for write in [false, true] {
        for shell in [false, true] {
            let tools = root.tools(write, shell);
            assert_eq!(tools.can_write(), write);
            assert_eq!(tools.can_shell(), shell);
            let definitions = tools.definitions();
            assert_eq!(names(&tools), {
                let mut expected = vec![
                    "read_file",
                    "view_image",
                    "list_dir",
                    "find_files",
                    "grep_search",
                    "load_skill",
                    "code_definition",
                    "code_references",
                    "code_symbols",
                    "code_hover",
                    "code_diagnostics",
                    "repo_map",
                ];
                if write {
                    expected.extend([
                        "apply_patch",
                        "office_create",
                        "write_file",
                        "edit_file",
                        "ast_edit",
                    ]);
                }
                if shell {
                    expected.extend([
                        "shell",
                        "desktop_windows",
                        "desktop_observe",
                        "desktop_act",
                        "desktop_reflex",
                    ]);
                }
                expected
            });
            for definition in &definitions {
                assert_eq!(definition["type"], "function");
                assert_eq!(
                    definition["function"]["parameters"]["additionalProperties"],
                    false
                );
                for key in definition["function"]["parameters"]["required"]
                    .as_array()
                    .unwrap()
                {
                    assert!(
                        definition["function"]["parameters"]["properties"]
                            .get(key.as_str().unwrap())
                            .is_some()
                    );
                }
            }
            assert_eq!(
                definition_required(&tools, "read_file"),
                json!(["path"]).to_string()
            );
            if write {
                assert_eq!(
                    definition_required(&tools, "edit_file"),
                    json!(["path"]).to_string()
                );
            }
            if shell {
                assert_eq!(
                    definition_required(&tools, "shell"),
                    json!(["command"]).to_string()
                );
            }
            let marker = root.0.join(format!("shell-{write}-{shell}"));
            let _ = std::fs::remove_file(&marker);
            let write_result = call(
                &tools,
                "write_file",
                json!({"path":"file", "content":"hello"}),
            )
            .await;
            if write {
                write_result.unwrap();
                assert_eq!(std::fs::read_to_string(root.0.join("file")).unwrap(), "hello");
            } else {
                assert_eq!(write_result.unwrap_err().to_string(), "tool permission denied");
                assert!(!root.0.join("file").exists(), "denied write must leave no file");
            }
            let edit_result = if write {
                call(
                    &tools,
                    "edit_file",
                    json!({"path":"file", "target":"hello", "replacement":"hi"}),
                )
                .await
            } else {
                std::fs::write(root.0.join("edit-denied-target"), "hello").unwrap();
                call(
                    &tools,
                    "edit_file",
                    json!({"path":"edit-denied-target", "target":"hello", "replacement":"hi"}),
                )
                .await
            };
            if write {
                edit_result.unwrap();
                assert_eq!(std::fs::read_to_string(root.0.join("file")).unwrap(), "hi");
            } else {
                assert_eq!(edit_result.unwrap_err().to_string(), "tool permission denied");
                assert_eq!(
                    std::fs::read_to_string(root.0.join("edit-denied-target")).unwrap(),
                    "hello",
                    "denied edit must not change bytes"
                );
            }
            let shell_result = call(
                &tools,
                "shell",
                json!({"command": format!("printf hello; printf x > '{}'", marker.display())}),
            )
            .await;
            if shell {
                let output = shell_result.unwrap();
                assert!(output.contains("hello"), "{output}");
                assert_eq!(std::fs::read_to_string(&marker).unwrap(), "x");
            } else {
                assert_eq!(shell_result.unwrap_err().to_string(), "tool permission denied");
                assert!(!marker.exists(), "denied shell must not execute");
            }
            for (name, args) in [
                ("find_files", json!({"pattern":"file"})),
                ("grep_search", json!({"query":"hi"})),
            ] {
                assert!(call(&tools, name, args).await.is_ok(), "{name}");
            }
        }
    }
    assert_eq!(
        call(&root.tools(true, true), "unknown", json!({}))
            .await
            .unwrap_err()
            .to_string(),
        "unknown tool"
    );
    assert!(
        call(
            &root.tools(true, true),
            "desktop_act",
            json!({"action":"open_app","target":"calc","confirmed":true})
        )
        .await
        .is_err()
    );
    assert!(
        call(
            &root.tools(true, true),
            "read_file",
            json!({"path":"file", "extra":true})
        )
        .await
        .is_err()
    );
}

#[tokio::test]
async fn desktop_reflex_validates_arguments_without_desktop_action() {
    let root = Root::new();
    let denied = call(
        &root.tools(false, false),
        "desktop_reflex",
        json!({"command":"下一页"}),
    )
    .await
    .unwrap_err()
    .to_string();
    assert_eq!(denied, "tool permission denied");
    let tools = root.tools(false, true);
    for (args, expected) in [
        (json!({}), "desktop_reflex: command must be a string"),
        (
            json!({"command":7}),
            "desktop_reflex: command must be a string",
        ),
        (
            json!({"command":"下一页","extra":true}),
            "desktop_reflex: unknown argument extra",
        ),
    ] {
        assert_eq!(
            call(&tools, "desktop_reflex", args)
                .await
                .unwrap_err()
                .to_string(),
            expected
        );
    }
    // A model-supplied `confirmed` grants nothing and is not a validation error:
    // the page-down reflex is Safe, so it runs (or fails on the headless display)
    // without ever consulting a flag the model controls.
    let with_flag = call(
        &tools,
        "desktop_reflex",
        json!({"command":"下一页","confirmed":true}),
    )
    .await
    .unwrap_err()
    .to_string();
    assert!(
        !with_flag.contains("unknown argument"),
        "{with_flag}"
    );
}

#[tokio::test]
async fn desktop_gate_routes_sensitive_actions_to_the_host() {
    let root = Root::new();
    let (tx, rx) = tokio::sync::mpsc::channel(4);
    let rx = std::sync::Arc::new(tokio::sync::Mutex::new(rx));
    let tools = root.tools(false, true).with_approvals(tx);
    let sensitive = json!({"action":"open_app","target":"calc","confirmed":true});
    // Allow: the action runs (and on this headless host fails on the missing
    // display/tool, never on an approval error). The call is awaited in a task so the
    // host can answer while the tool is parked on the gate.
    let run = tokio::spawn({
        let tools = tools.clone();
        let sensitive = sensitive.clone();
        async move { call(&tools, "desktop_act", sensitive).await.unwrap_err().to_string() }
    });
    let approval = rx.lock().await.recv().await.unwrap();
    assert_eq!(approval.name, "desktop desktop_act");
    assert!(approval.once_only);
    assert!(approval.summary.contains("open_app"), "{}", approval.summary);
    approval.reply.send(crate::engine::Decision::Once).expect("tool still waiting");
    let out = run.await.unwrap();
    assert!(!out.contains("approval"), "{out}");
    // Deny: refused, not executed, never retried.
    let host = tokio::spawn({
        let rx = rx.clone();
        async move {
            let approval = rx.lock().await.recv().await.unwrap();
            approval.reply.send(crate::engine::Decision::Deny).expect("tool still waiting");
        }
    });
    let denied = call(&tools, "desktop_act", sensitive.clone()).await.unwrap_err().to_string();
    host.await.unwrap();
    assert!(denied.contains("denied by the host approval gate"), "{denied}");
    assert!(denied.contains("not executed"), "{denied}");
    // Cancel (prompt dropped): a refusal, never a silent approval.
    let host = tokio::spawn({
        let rx = rx.clone();
        async move {
            drop(rx.lock().await.recv().await.unwrap());
        }
    });
    let cancelled = call(&tools, "desktop_act", sensitive.clone()).await.unwrap_err().to_string();
    host.await.unwrap();
    assert!(cancelled.contains("approval prompt was cancelled"), "{cancelled}");
    // Without a gate the sensitive action is refused; the model's flag is irrelevant.
    let bare = Root::new().tools(false, true);
    let out = call(&bare, "desktop_act", sensitive).await.unwrap_err().to_string();
    assert!(out.contains("not attached here"), "{out}");
}

/// The allow leg proven by its side effect: a host-approved sensitive action reaches
/// the driver, and a denied one never does. A fake `gnome-calculator` first on PATH
/// records its argv; the approval decides which of the two identical calls ran.
#[cfg(all(unix, not(target_os = "macos")))]
#[tokio::test]
async fn desktop_approved_action_runs_and_denied_never_reaches_the_driver() {
    if crate::run_env_fixture_in_child() { return; }
    use std::ffi::OsString;

    struct EnvGuard {
        previous: Vec<(&'static str, Option<OsString>)>,
    }
    impl Drop for EnvGuard {
        fn drop(&mut self) {
            // SAFETY: this test runs with --test-threads=1 and restores every variable.
            unsafe {
                for (name, value) in &self.previous {
                    match value {
                        Some(v) => std::env::set_var(name, v),
                        None => std::env::remove_var(name),
                    }
                }
            }
        }
    }

    let root = Root::new();
    let bin = root.0.join("bin");
    let ran = root.0.join("calculator-ran");
    std::fs::create_dir_all(&bin).unwrap();
    let tool = bin.join("gnome-calculator");
    std::fs::write(
        &tool,
        format!("#!/bin/sh\nprintf '%s' \"$@\" > '{}'\n", ran.display()),
    )
    .unwrap();
    std::fs::set_permissions(&tool, std::fs::Permissions::from_mode(0o755)).unwrap();
    let mut env = EnvGuard { previous: Vec::new() };
    for name in ["PATH", "DISPLAY", "WAYLAND_DISPLAY", "LYONFALL_DESKTOP_SOCKET"] {
        env.previous.push((name, std::env::var_os(name)));
    }
    // SAFETY: this test runs with --test-threads=1 and EnvGuard restores every variable.
    unsafe {
        std::env::set_var("PATH", &bin);
        std::env::set_var("DISPLAY", ":99");
        std::env::remove_var("WAYLAND_DISPLAY");
        std::env::remove_var("LYONFALL_DESKTOP_SOCKET");
    }
    let (tx, mut rx) = tokio::sync::mpsc::channel(4);
    let tools = root.tools(false, true).with_approvals(tx);
    let open = json!({"command":"open calculator"});
    // Allowed once: the driver runs and the call succeeds with its own summary.
    let run = tokio::spawn({
        let tools = tools.clone();
        let open = open.clone();
        async move { call(&tools, "desktop_reflex", open).await.map_err(|e| e.to_string()) }
    });
    let approval = rx.recv().await.unwrap();
    assert!(approval.once_only && approval.summary.contains("open_app"), "{}", approval.summary);
    approval.reply.send(crate::engine::Decision::Once).expect("tool still waiting");
    let out = run.await.unwrap().expect("an approved action succeeds");
    assert!(out.contains("calculator"), "{out}");
    // The driver is launched asynchronously: poll for its marker instead of racing it.
    let mut marker = None;
    for _ in 0..20 {
        if let Ok(text) = std::fs::read_to_string(&ran) {
            marker = Some(text);
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    assert_eq!(marker.as_deref(), Some(""), "the driver was launched with no arguments");
    // The same call again prompts again: a grant is once-only, so deny it and the
    // driver is not launched a second time.
    std::fs::remove_file(&ran).unwrap();
    let run = tokio::spawn({
        let tools = tools.clone();
        let open = open.clone();
        async move { call(&tools, "desktop_reflex", open).await.map_err(|e| e.to_string()) }
    });
    let approval = rx.recv().await.expect("a second identical call prompts again");
    approval.reply.send(crate::engine::Decision::Deny).expect("tool still waiting");
    let refused = run.await.unwrap().expect_err("a denied action fails");
    assert!(refused.contains("denied by the host approval gate") && refused.contains("not executed"), "{refused}");
    assert!(!ran.exists(), "a denied action reached the driver");
}

#[cfg(not(target_os = "macos"))]
#[tokio::test]
async fn desktop_tools_do_not_block_the_async_runtime() {
    if crate::run_env_fixture_in_child() { return; }
    use std::ffi::OsString;
    use std::time::{Duration, Instant};

    struct EnvGuard {
        previous: Vec<(&'static str, Option<OsString>)>,
    }
    impl Drop for EnvGuard {
        fn drop(&mut self) {
            // SAFETY: this test runs with --test-threads=1 and restores every variable.
            unsafe {
                for (name, value) in &self.previous {
                    match value {
                        Some(v) => std::env::set_var(name, v),
                        None => std::env::remove_var(name),
                    }
                }
            }
        }
    }

    let root = Root::new();
    let bin = root.0.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let wmctrl = bin.join("wmctrl");
    std::fs::write(
        &wmctrl,
        "#!/bin/sh\n/bin/sleep 0.5\nprintf '0x1 1 fakeapp Fake Window\\n'\n",
    )
    .unwrap();
    std::fs::set_permissions(&wmctrl, std::fs::Permissions::from_mode(0o755)).unwrap();
    let mut env = EnvGuard { previous: Vec::new() };
    for name in ["PATH", "DISPLAY", "WAYLAND_DISPLAY", "LYONFALL_DESKTOP_SOCKET"] {
        env.previous.push((name, std::env::var_os(name)));
    }
    // SAFETY: this test runs with --test-threads=1 and EnvGuard restores every variable.
    unsafe {
        std::env::set_var("PATH", &bin);
        std::env::set_var("DISPLAY", ":99");
        std::env::remove_var("WAYLAND_DISPLAY");
        std::env::remove_var("LYONFALL_DESKTOP_SOCKET");
    }
    let tools = root.tools(false, true);
    for (name, args) in [
        ("desktop_windows", json!({})),
        ("desktop_observe", json!({"include_image": false})),
    ] {
        let started = Instant::now();
        let tick = tokio::spawn(async {
            tokio::time::sleep(Duration::from_millis(25)).await;
            Instant::now()
        });
        let out = call(&tools, name, args).await.unwrap();
        let finished = started.elapsed();
        let tick_at = tick.await.unwrap();
        let tick_delay = tick_at.duration_since(started);
        assert!(out.contains("fakeapp"), "{name}: {out}");
        assert!(
            finished >= Duration::from_millis(400),
            "{name}: fake wmctrl did not run for its full duration: {finished:?}"
        );
        assert!(
            tick_delay < Duration::from_millis(200),
            "{name}: async runtime was blocked for {tick_delay:?} while the desktop tool ran for {finished:?}"
        );
    }
    drop(env);
}

#[test]
fn cancelled_pending_desktop_job_skips_side_effect() {
    let root = Root::new();
    let marker = root.0.join("pending-job-ran");
    let cancel = crate::desktop::DesktopCancel::new();
    cancel.cancel();
    let result = run_desktop_job(cancel, |_| {
        std::fs::write(&marker, b"ran")?;
        Ok(())
    });
    assert!(result.is_err());
    assert!(
        !marker.exists(),
        "queued desktop job executed its side effect after cancellation"
    );
}

#[cfg(not(target_os = "macos"))]
#[tokio::test]
async fn cancelled_desktop_act_kills_fake_driver_before_side_effect() {
    if crate::run_env_fixture_in_child() { return; }
    use std::ffi::OsString;
    use std::time::Duration;

    struct EnvGuard {
        previous: Vec<(&'static str, Option<OsString>)>,
    }
    impl Drop for EnvGuard {
        fn drop(&mut self) {
            // SAFETY: this test runs with --test-threads=1 and restores every variable.
            unsafe {
                for (name, value) in &self.previous {
                    match value {
                        Some(v) => std::env::set_var(name, v),
                        None => std::env::remove_var(name),
                    }
                }
            }
        }
    }

    let root = Root::new();
    let bin = root.0.join("bin");
    let started = root.0.join("act-started");
    let done = root.0.join("act-done");
    std::fs::create_dir_all(&bin).unwrap();
    let tool = bin.join("xdotool");
    std::fs::write(
        &tool,
        format!(
            "#!/bin/sh\nprintf started > '{}'\n/bin/sleep 0.8\nprintf done > '{}'\n",
            started.display(),
            done.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&tool, std::fs::Permissions::from_mode(0o755)).unwrap();
    let mut env = EnvGuard { previous: Vec::new() };
    for name in ["PATH", "DISPLAY", "WAYLAND_DISPLAY", "LYONFALL_DESKTOP_SOCKET"] {
        env.previous.push((name, std::env::var_os(name)));
    }
    // SAFETY: this test runs with --test-threads=1 and EnvGuard restores every variable.
    unsafe {
        std::env::set_var("PATH", &bin);
        std::env::set_var("DISPLAY", ":99");
        std::env::remove_var("WAYLAND_DISPLAY");
        std::env::remove_var("LYONFALL_DESKTOP_SOCKET");
    }
    let tools = root.tools(false, true);
    let outcome = tokio::time::timeout(
        Duration::from_millis(300),
        call(&tools, "desktop_act", json!({"action":"page_down"})),
    )
    .await;
    assert!(
        outcome.is_err(),
        "desktop_act must stop when its caller future is dropped"
    );
    assert!(started.exists(), "fake xdotool should have started");
    tokio::time::sleep(Duration::from_millis(900)).await;
    assert!(
        !done.exists(),
        "cancelled desktop action executed its side effect"
    );
    drop(env);
}

#[cfg(not(target_os = "macos"))]
#[tokio::test]
async fn cancelled_desktop_observe_kills_fake_screenshot_driver() {
    if crate::run_env_fixture_in_child() { return; }
    use std::ffi::OsString;
    use std::time::Duration;

    struct EnvGuard {
        previous: Vec<(&'static str, Option<OsString>)>,
    }
    impl Drop for EnvGuard {
        fn drop(&mut self) {
            // SAFETY: this test runs with --test-threads=1 and restores every variable.
            unsafe {
                for (name, value) in &self.previous {
                    match value {
                        Some(v) => std::env::set_var(name, v),
                        None => std::env::remove_var(name),
                    }
                }
            }
        }
    }

    let root = Root::new();
    let bin = root.0.join("bin");
    let tmp = root.0.join("tmp");
    let started = root.0.join("shot-started");
    let done = root.0.join("shot-done");
    std::fs::create_dir_all(&bin).unwrap();
    std::fs::create_dir_all(&tmp).unwrap();
    let tool = bin.join("grim");
    std::fs::write(
        &tool,
        format!(
            "#!/bin/sh\nprintf started > '{}'\nout=\"\"\nfor arg in \"$@\"; do out=\"$arg\"; done\n/bin/sleep 0.8\nprintf done > '{}'\n[ -n \"$out\" ] || exit 2\nprintf '%s' 'fake-png' > \"$out\"\n",
            started.display(),
            done.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&tool, std::fs::Permissions::from_mode(0o755)).unwrap();
    let mut env = EnvGuard { previous: Vec::new() };
    for name in [
        "TMPDIR",
        "PATH",
        "DISPLAY",
        "WAYLAND_DISPLAY",
        "XDG_SESSION_TYPE",
        "LYONFALL_DESKTOP_SOCKET",
    ] {
        env.previous.push((name, std::env::var_os(name)));
    }
    // SAFETY: this test runs with --test-threads=1 and EnvGuard restores every variable.
    unsafe {
        std::env::set_var("TMPDIR", &tmp);
        std::env::set_var("PATH", &bin);
        std::env::set_var("DISPLAY", ":99");
        std::env::set_var("WAYLAND_DISPLAY", "wayland-test");
        std::env::set_var("XDG_SESSION_TYPE", "wayland");
        std::env::remove_var("LYONFALL_DESKTOP_SOCKET");
    }
    let tools = root.tools(false, true);
    let outcome = tokio::time::timeout(
        Duration::from_millis(300),
        call(
            &tools,
            "desktop_observe",
            json!({"include_image": true}),
        ),
    )
    .await;
    assert!(
        outcome.is_err(),
        "desktop_observe must stop when its caller future is dropped"
    );
    assert!(started.exists(), "fake grim should have started");
    tokio::time::sleep(Duration::from_millis(900)).await;
    assert!(
        !done.exists(),
        "cancelled desktop_observe ran its capture side effect"
    );
    assert_eq!(
        std::fs::read_dir(&tmp).unwrap().count(),
        0,
        "cancelled capture must clean up its private temp dir"
    );
    drop(env);
}

#[test]
fn queued_tokio_blocking_job_skips_side_effect_after_cancel() {
    let root = Root::new();
    let marker = root.0.join("queued-tokio-ran");
    let (entered_tx, entered_rx) = std::sync::mpsc::channel();
    let gate = std::sync::Arc::new((
        std::sync::Mutex::new(false),
        std::sync::Condvar::new(),
    ));
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .max_blocking_threads(1)
        .build()
        .unwrap();
    rt.block_on(async {
        let gate_clone = gate.clone();
        let blocker = tokio::task::spawn_blocking(move || {
            let _ = entered_tx.send(());
            let (lock, cv) = &*gate_clone;
            let mut released = lock.lock().unwrap();
            while !*released {
                released = cv.wait(released).unwrap();
            }
        });
        entered_rx.recv().unwrap();
        let marker_clone = marker.clone();
        let job = tokio::spawn(run_desktop_blocking(move |_cancel| {
            std::fs::write(&marker_clone, b"ran")?;
            Ok(())
        }));
        tokio::task::yield_now().await;
        job.abort();
        let _ = job.await;
        {
            let (lock, cv) = &*gate;
            let mut released = lock.lock().unwrap();
            *released = true;
            cv.notify_all();
        }
        let _ = blocker.await;
        let (done_tx, done_rx) = tokio::sync::oneshot::channel();
        tokio::task::spawn_blocking(move || {
            let _ = done_tx.send(());
        });
        tokio::time::timeout(std::time::Duration::from_secs(2), done_rx)
            .await
            .expect("queued job should run after the blocker releases")
            .unwrap();
    });
    assert!(
        !marker.exists(),
        "queued Tokio blocking job executed its side effect after cancellation"
    );
}

#[cfg(not(target_os = "macos"))]
#[tokio::test]
async fn dropping_slow_save_note_future_returns_without_blocking_on_drop() {
    if crate::run_env_fixture_in_child() { return; }
    use std::ffi::OsString;
    use std::os::unix::ffi::OsStrExt;
    use std::time::{Duration, Instant};

    struct EnvGuard {
        previous: Vec<(&'static str, Option<OsString>)>,
    }
    impl Drop for EnvGuard {
        fn drop(&mut self) {
            // SAFETY: this test runs with --test-threads=1 and restores every variable.
            unsafe {
                for (name, value) in &self.previous {
                    match value {
                        Some(v) => std::env::set_var(name, v),
                        None => std::env::remove_var(name),
                    }
                }
            }
        }
    }

    let root = Root::new();
    let data = root.0.join("data");
    let note_dir = data.join("lyon");
    std::fs::create_dir_all(&note_dir).unwrap();
    let notes = note_dir.join("notes.md");
    let c_notes = std::ffi::CString::new(notes.as_os_str().as_bytes()).unwrap();
    assert_eq!(unsafe { libc::mkfifo(c_notes.as_ptr(), 0o600) }, 0);
    let watchdog_notes = c_notes.clone();
    let watchdog = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(1000));
        let fd = unsafe { libc::open(watchdog_notes.as_ptr(), libc::O_RDONLY | libc::O_NONBLOCK) };
        if fd >= 0 {
            std::thread::sleep(Duration::from_millis(150));
            unsafe { libc::close(fd) };
        }
    });
    let mut env = EnvGuard { previous: Vec::new() };
    for name in ["XDG_DATA_HOME", "LYONFALL_DESKTOP_SOCKET"] {
        env.previous.push((name, std::env::var_os(name)));
    }
    // SAFETY: this test runs with --test-threads=1 and EnvGuard restores every variable.
    unsafe {
        std::env::set_var("XDG_DATA_HOME", &data);
        std::env::remove_var("LYONFALL_DESKTOP_SOCKET");
    }
    let tools = root.tools(false, true);
    let started = Instant::now();
    let outcome = tokio::time::timeout(
        Duration::from_millis(300),
        call(
            &tools,
            "desktop_act",
            json!({"action":"save_note","target":"slow-note"}),
        ),
    )
    .await;
    let elapsed = started.elapsed();
    assert!(outcome.is_err(), "slow save_note should be cancelled by the timeout");
    assert!(
        elapsed < Duration::from_millis(700),
        "dropping the slow save_note future blocked on cancellation: {elapsed:?}"
    );
    let fd = unsafe { libc::open(c_notes.as_ptr(), libc::O_RDONLY | libc::O_NONBLOCK) };
    assert!(fd >= 0, "open FIFO reader");
    tokio::time::sleep(Duration::from_millis(150)).await;
    unsafe { libc::close(fd) };
    drop(env);
    let _ = watchdog.join();
}

#[cfg(not(target_os = "macos"))]
#[tokio::test]
async fn cancelled_desktop_windows_kills_fake_wmctrl_output() {
    if crate::run_env_fixture_in_child() { return; }
    use std::ffi::OsString;
    use std::time::Duration;

    struct EnvGuard {
        previous: Vec<(&'static str, Option<OsString>)>,
    }
    impl Drop for EnvGuard {
        fn drop(&mut self) {
            // SAFETY: this test runs with --test-threads=1 and restores every variable.
            unsafe {
                for (name, value) in &self.previous {
                    match value {
                        Some(v) => std::env::set_var(name, v),
                        None => std::env::remove_var(name),
                    }
                }
            }
        }
    }

    let root = Root::new();
    let bin = root.0.join("bin");
    let started = root.0.join("windows-started");
    let done = root.0.join("windows-done");
    std::fs::create_dir_all(&bin).unwrap();
    let tool = bin.join("wmctrl");
    std::fs::write(
        &tool,
        format!(
            "#!/bin/sh\nprintf started > '{}'\n/bin/sleep 0.8\nprintf done > '{}'\nprintf '0x1 1 fakeapp Fake Window\\n'\n",
            started.display(),
            done.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&tool, std::fs::Permissions::from_mode(0o755)).unwrap();
    let mut env = EnvGuard { previous: Vec::new() };
    for name in ["PATH", "DISPLAY", "WAYLAND_DISPLAY", "LYONFALL_DESKTOP_SOCKET"] {
        env.previous.push((name, std::env::var_os(name)));
    }
    // SAFETY: this test runs with --test-threads=1 and EnvGuard restores every variable.
    unsafe {
        std::env::set_var("PATH", &bin);
        std::env::set_var("DISPLAY", ":99");
        std::env::remove_var("WAYLAND_DISPLAY");
        std::env::remove_var("LYONFALL_DESKTOP_SOCKET");
    }
    let tools = root.tools(false, true);
    let outcome = tokio::time::timeout(
        Duration::from_millis(300),
        call(&tools, "desktop_windows", json!({})),
    )
    .await;
    assert!(
        outcome.is_err(),
        "desktop_windows must stop when its caller future is dropped"
    );
    assert!(started.exists(), "fake wmctrl should have started");
    tokio::time::sleep(Duration::from_millis(900)).await;
    assert!(
        !done.exists(),
        "cancelled window-list helper completed its fake command"
    );
    drop(env);
}

#[cfg(not(target_os = "macos"))]
#[tokio::test]
async fn async_desktop_reflex_inspect_screen_stays_local_without_bridge() {
    if crate::run_env_fixture_in_child() { return; }
    use std::ffi::OsString;
    use std::os::unix::net::UnixListener;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    struct EnvGuard {
        previous: Vec<(&'static str, Option<OsString>)>,
    }
    impl Drop for EnvGuard {
        fn drop(&mut self) {
            // SAFETY: this test runs with --test-threads=1 and restores every variable.
            unsafe {
                for (name, value) in &self.previous {
                    match value {
                        Some(v) => std::env::set_var(name, v),
                        None => std::env::remove_var(name),
                    }
                }
            }
        }
    }

    let root = Root::new();
    let bin = root.0.join("bin");
    let marker = root.0.join("async-reflex-local-ran");
    std::fs::create_dir_all(&bin).unwrap();
    let wmctrl = bin.join("wmctrl");
    std::fs::write(
        &wmctrl,
        format!(
            "#!/bin/sh\nprintf x > '{}'\nprintf '0x1 1 localapp host LocalWindow\\n'\n",
            marker.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&wmctrl, std::fs::Permissions::from_mode(0o755)).unwrap();
    let sock = std::path::PathBuf::from("/tmp")
        .join(format!("lyon047-async-reflex-{}.sock", std::process::id()));
    let _ = std::fs::remove_file(&sock);
    let listener = UnixListener::bind(&sock).unwrap();
    listener.set_nonblocking(true).unwrap();
    let accepted = Arc::new(AtomicBool::new(false));
    let stop = Arc::new(AtomicBool::new(false));
    let server = {
        let accepted = accepted.clone();
        let stop = stop.clone();
        std::thread::spawn(move || {
            while !stop.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        accepted.store(true, Ordering::SeqCst);
                        std::thread::sleep(std::time::Duration::from_millis(800));
                        drop(stream);
                        break;
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(std::time::Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        })
    };
    let mut env = EnvGuard { previous: Vec::new() };
    for name in [
        "PATH",
        "DISPLAY",
        "WAYLAND_DISPLAY",
        "XDG_SESSION_TYPE",
        "LYONFALL_DESKTOP_SOCKET",
    ] {
        env.previous.push((name, std::env::var_os(name)));
    }
    // SAFETY: this test runs with --test-threads=1 and EnvGuard restores every variable.
    unsafe {
        std::env::set_var("PATH", &bin);
        std::env::set_var("DISPLAY", ":99");
        std::env::remove_var("WAYLAND_DISPLAY");
        std::env::remove_var("XDG_SESSION_TYPE");
        std::env::set_var("LYONFALL_DESKTOP_SOCKET", &sock);
    }
    let tools = root.tools(false, true);
    let out = call(&tools, "desktop_reflex", json!({"command":"看看屏幕"}))
        .await
        .unwrap();
    stop.store(true, Ordering::SeqCst);
    let _ = server.join();
    assert!(
        !accepted.load(Ordering::SeqCst),
        "async desktop_reflex submitted an InspectScreen request to the bridge"
    );
    assert!(marker.exists(), "async reflex did not use the local window helper");
    assert!(out.contains("LocalWindow"), "{out}");
    let _ = std::fs::remove_file(&sock);
    drop(env);
}

fn definition_required(tools: &Tools, name: &str) -> String {
    tools
        .definitions()
        .iter()
        .find(|definition| definition["function"]["name"] == name)
        .unwrap()["function"]["parameters"]["required"]
        .to_string()
}

#[tokio::test]
async fn files_stay_within_root_and_reject_links() {
    let root = Root::new();
    let outside = Root::new();
    std::fs::write(outside.0.join("secret"), "untouched").unwrap();
    symlink(&outside.0, root.0.join("escape")).unwrap();
    symlink(outside.0.join("secret"), root.0.join("link")).unwrap();
    std::fs::hard_link(outside.0.join("secret"), root.0.join("hardlink")).unwrap();
    let tools = root.tools(true, false);
    for path in [
        "../secret",
        "/etc/passwd",
        "escape/secret",
        "link",
        "hardlink",
    ] {
        assert!(
            call(&tools, "read_file", json!({"path":path}))
                .await
                .is_err(),
            "{path}"
        );
        assert!(
            call(
                &tools,
                "write_file",
                json!({"path":path,"content":"changed"})
            )
            .await
            .is_err(),
            "{path}"
        );
        assert!(
            call(
                &tools,
                "edit_file",
                json!({"path":path,"target":"untouched","replacement":"changed"})
            )
            .await
            .is_err(),
            "{path}"
        );
    }
    assert!(
        call(
            &tools,
            "write_file",
            json!({"path":"hardlink","content":"changed"})
        )
        .await
        .is_err()
    );
    assert_eq!(
        std::fs::read_to_string(outside.0.join("secret")).unwrap(),
        "untouched"
    );
    assert!(
        call(&tools, "list_dir", json!({"path":"escape"}))
            .await
            .is_err()
    );
    assert!(
        call(
            &tools,
            "grep_search",
            json!({"query":"untouched", "path":"escape"})
        )
        .await
        .is_err()
    );
    assert_eq!(
        call(&tools, "grep_search", json!({"query":"untouched"}))
            .await
            .unwrap(),
        "No matches."
    );
    assert_eq!(find(&tools, "secret").await, list(&[]));
    assert!(
        call(
            &tools,
            "write_file",
            json!({"path":".","content":"changed"})
        )
        .await
        .is_err()
    );
    call(
        &tools,
        "write_file",
        json!({"path":"sub/file","content":"hello λ"}),
    )
    .await
    .unwrap();
    assert_eq!(
        call(&tools, "read_file", json!({"path":"sub/file"}))
            .await
            .unwrap(),
        "1: hello λ\n"
    );
    assert_eq!(
        call(&tools, "list_dir", json!({"path":"sub"}))
            .await
            .unwrap(),
        "[\"file\"]"
    );
    assert_eq!(find(&tools, "file").await, list(&["sub/file"]));
    assert_eq!(find(&tools, "b/fi").await, list(&["sub/file"]));
    assert_eq!(
        grep(&tools, json!({"query":"hello λ"})).await,
        "sub/file:1: hello λ\n"
    );
    call(
        &tools,
        "write_file",
        json!({"path":"sub/file","content":"replacement"}),
    )
    .await
    .unwrap();
    assert_eq!(
        std::fs::read_to_string(root.0.join("sub/file")).unwrap(),
        "replacement"
    );
}

#[tokio::test]
async fn output_and_write_sizes_are_bounded() {
    let root = Root::new();
    let tools = root.tools(true, true);
    std::fs::write(root.0.join("large"), vec![b'a'; FILE_LIMIT + 1]).unwrap();
    assert!(
        call(&tools, "read_file", json!({"path":"large"}))
            .await
            .is_err()
    );
    assert!(
        call(
            &tools,
            "write_file",
            json!({"path":"new","content":"a".repeat(WRITE_LIMIT+1)})
        )
        .await
        .is_err()
    );
    assert!(!root.0.join("new").exists());
    assert!(
        call(&tools, "shell", json!({"command":"yes x","timeout_secs":1}))
            .await
            .is_err()
    );
    std::fs::create_dir(root.0.join("crowded")).unwrap();
    let stem = "n".repeat(250);
    for index in 0..=OUTPUT_LIMIT / 256 {
        std::fs::write(root.0.join("crowded").join(format!("{stem}{index:04}")), "").unwrap();
    }
    let error = call(&tools, "list_dir", json!({"path":"crowded"}))
        .await
        .unwrap_err();
    assert!(error.to_string().contains("limit"), "{error}");
    std::fs::write(root.0.join("lines"), "\n".repeat(FILE_LIMIT)).unwrap();
    // Every line carries a `N: ` prefix, so FILE_LIMIT empty lines number well past
    // the output limit; a read of all of them is refused like any oversized file
    // while a bounded range still comes back, and the read without a range answers
    // with the outline a long file gets by default.
    let outline = call(&tools, "read_file", json!({"path":"lines"}))
        .await
        .unwrap();
    assert!(
        outline.contains("lines (over 400): showing lines 1-60"),
        "{outline}"
    );
    assert!(outline.ends_with("60: \n"), "{outline}");
    assert!(outline.len() < 4096, "{} bytes", outline.len());
    for args in [
        json!({"path":"lines", "full":true}),
        json!({"path":"lines", "start_line":1}),
    ] {
        let error = call(&tools, "read_file", args.clone())
            .await
            .unwrap_err();
        assert!(error.to_string().contains("limit"), "{args}: {error}");
    }
    assert_eq!(
        call(
            &tools,
            "read_file",
            json!({"path":"lines", "start_line":1, "end_line":2})
        )
        .await
        .unwrap(),
        "1: \n2: \n"
    );
}

#[tokio::test]
async fn edit_file_failure_quotes_the_closest_passages() {
    let root = Root::new();
    let tools = root.tools(true, false);
    let path = root.0.join("main.rs");
    let original = "fn main() {\n    let rows = load();\n    rows.iter().for_each(|row| {\n        println!(\"{row}\");\n    }) }),\n    finish(rows);\n}\n";
    std::fs::write(&path, original).unwrap();
    // One `)` short of the file's `}) }),`, and wrongly indented.
    let error = call(
        &tools,
        "edit_file",
        json!({"path":"main.rs","target":"        }) }));\n    finish(rows);","replacement":"x"}),
    )
    .await
    .unwrap_err()
    .to_string();
    assert!(error.contains("found 0 times"), "{error}");
    assert!(error.contains("closest passages"), "{error}");
    assert!(error.contains("candidate 1: lines 5-6"), "{error}");
    assert!(error.contains("2:     let rows = load();"), "{error}");
    assert!(error.contains("5:     }) }),"), "{error}");
    assert!(
        error.contains("brackets: line 5 has `)` 2 vs 3 (file vs target)"),
        "{error}"
    );
    assert!(error.len() <= 2048, "{} bytes: {error}", error.len());
    assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
    // A target that is not in the file at all gets no invented candidate.
    let error = call(
        &tools,
        "edit_file",
        json!({"path":"main.rs","target":"entirely unrelated words here","replacement":"x"}),
    )
    .await
    .unwrap_err()
    .to_string();
    assert!(error.contains("found 0 times"), "{error}");
    assert!(error.contains("no similar passage"), "{error}");
    // A whitespace-only target that is not in the file fails just as plainly.
    let error = call(
        &tools,
        "edit_file",
        json!({"path":"main.rs","target":"\t","replacement":"x"}),
    )
    .await
    .unwrap_err()
    .to_string();
    assert!(
        error.contains("found 0 times") && error.contains("no similar passage"),
        "{error}"
    );
    // Two occurrences: their lines are named, and a line range picks one of them.
    let path = root.0.join("pair.rs");
    std::fs::write(&path, "a {\n    go(1);\n}\nb {\n    go(2);\n}\n").unwrap();
    let error = call(&tools, "edit_file", json!({"path":"pair.rs","target":"}\n","replacement":"x"}))
        .await
        .unwrap_err()
        .to_string();
    assert!(error.contains("found at least 2 times"), "{error}");
    assert!(error.contains("occurrences start at lines 3, 6"), "{error}");
    assert!(error.contains("start_line/end_line"), "{error}");
    assert_eq!(
        call(
            &tools,
            "edit_file",
            json!({"path":"pair.rs","start_line":6,"end_line":6,"replacement":"} // b\n"})
        )
        .await
        .unwrap(),
        "File edited. Line 6 replaced."
    );
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        "a {\n    go(1);\n}\nb {\n    go(2);\n} // b\n"
    );
}

#[tokio::test]
async fn fs_p2_g4_c01_1_edit_crlf_and_ambiguity() {
    let root = Root::new();
    let tools = root.tools(true, false);
    let path = root.0.join("crlf.rs");
    let read = || std::fs::read(&path).unwrap();
    std::fs::write(&path, b"fn a() {\r\n    b();\r\n}\r\n").unwrap();
    // Exact match: a multi-line replacement keeps CRLF, never a bare LF.
    call(
        &tools,
        "edit_file",
        json!({"path":"crlf.rs","target":"    b();","replacement":"    b();\n    c();"}),
    )
    .await
    .unwrap();
    assert_eq!(read(), b"fn a() {\r\n    b();\r\n    c();\r\n}\r\n");
    // A target spanning a line ending is found through its own CRLF spelling...
    call(
        &tools,
        "edit_file",
        json!({"path":"crlf.rs","target":"    c();\r\n}","replacement":"    c();\r\n    d();\r\n}"}),
    )
    .await
    .unwrap();
    assert_eq!(read(), b"fn a() {\r\n    b();\r\n    c();\r\n    d();\r\n}\r\n");
    // ...and through the LF spelling the model usually sends (tolerant path).
    call(
        &tools,
        "edit_file",
        json!({"path":"crlf.rs","target":"    b();\n    c();","replacement":"    b();\n    cc();"}),
    )
    .await
    .unwrap();
    assert_eq!(read(), b"fn a() {\r\n    b();\r\n    cc();\r\n    d();\r\n}\r\n");
    assert!(!read().windows(2).any(|w| w == b"\n\r"), "mixed endings");

    // Ambiguity through whitespace variants reports the real count and lines, never 0:
    // no literal match exists, and the tolerant spelling occurs twice.
    std::fs::write(&path, b"a {\n  x(  1  );\n}\nb {\n   x(\t1\t);\n}\n").unwrap();
    let error = call(
        &tools,
        "edit_file",
        json!({"path":"crlf.rs","target":"x( 1 );\n}","replacement":"y"}),
    )
    .await
    .unwrap_err()
    .to_string();
    assert!(error.contains("found at least 2 times"), "{error}");
    assert!(error.contains("lines 2, 5"), "{error}");
    assert!(error.contains("start_line/end_line"), "{error}");
    assert_eq!(
        std::fs::read(&path).unwrap(),
        b"a {\n  x(  1  );\n}\nb {\n   x(\t1\t);\n}\n",
        "nothing changed"
    );
    // Genuinely absent stays 0.
    let error = call(
        &tools,
        "edit_file",
        json!({"path":"crlf.rs","target":"zzz();","replacement":"y"}),
    )
    .await
    .unwrap_err()
    .to_string();
    assert!(error.contains("found 0 times"), "{error}");
}

#[tokio::test]
async fn edit_file_matches_whitespace_tolerantly_when_unique() {
    let root = Root::new();
    let tools = root.tools(true, false);
    let path = root.0.join("lib.rs");
    let read = || std::fs::read_to_string(&path).unwrap();
    std::fs::write(
        &path,
        "mod a;\n\nimpl Tool {\n    fn run(&self) {\n        self.step(1,  2);\n    }\n}\n",
    )
    .unwrap();
    // Indented two spaces instead of four and spaced differently inside: nothing
    // else differs, so the edit goes through and says how it was matched.
    let out = call(
        &tools,
        "edit_file",
        json!({"path":"lib.rs","target":"  fn run(&self) {\n    self.step(1, 2);\n  }","replacement":"  fn run(&self) {\n    self.step(3, 4);\n  }"}),
    )
    .await
    .unwrap();
    assert!(out.contains("File edited."), "{out}");
    assert!(out.contains("edit 1 已按空白容错匹配"), "{out}");
    // A replacement written in the target's indentation is shifted to the file's.
    assert_eq!(
        read(),
        "mod a;\n\nimpl Tool {\n    fn run(&self) {\n      self.step(3, 4);\n    }\n}\n"
    );
    // One already written in the file's indentation is taken as is.
    let out = call(
        &tools,
        "edit_file",
        json!({"path":"lib.rs","target":"  fn run(&self) {\n    self.step(3, 4);\n  }","replacement":"    fn run(&self) {\n        self.step(5, 6);\n    }"}),
    )
    .await
    .unwrap();
    assert!(out.contains("已按空白容错匹配"), "{out}");
    assert_eq!(
        read(),
        "mod a;\n\nimpl Tool {\n    fn run(&self) {\n        self.step(5, 6);\n    }\n}\n"
    );
    // CRLF against LF, and a blank line the target left out, are whitespace too.
    std::fs::write(&path, "fn a() {\r\n\r\n    b();\r\n}\r\n").unwrap();
    let out = call(
        &tools,
        "edit_file",
        json!({"path":"lib.rs","target":"fn a() {\n    b();\n}\n","replacement":"fn a() {\n    c();\n}\n"}),
    )
    .await
    .unwrap();
    assert!(out.contains("已按空白容错匹配"), "{out}");
    assert_eq!(read(), "fn a() {\r\n    c();\r\n}\r\n");
    // Two places that differ from the target only in whitespace: still ambiguous.
    std::fs::write(&path, "a {\n\tx();\n}\nb {\nx();\n}\n").unwrap();
    let error = call(
        &tools,
        "edit_file",
        json!({"path":"lib.rs","target":"  x();\n}","replacement":"y"}),
    )
    .await
    .unwrap_err()
    .to_string();
    assert!(
        error.contains("found at least 2 times") && error.contains("after whitespace normalization"),
        "{error}"
    );
    assert!(error.contains("occurrences start at lines 2, 5"), "{error}");
    assert_eq!(read(), "a {\n\tx();\n}\nb {\nx();\n}\n");
}

#[tokio::test]
async fn edit_file_replaces_a_line_range() {
    let root = Root::new();
    let tools = root.tools(true, false);
    let path = root.0.join("range.txt");
    let read = || std::fs::read_to_string(&path).unwrap();
    std::fs::write(&path, "one\ntwo\nthree\nfour\nfive\n").unwrap();
    // Without a target the range alone says what to replace; the missing final
    // newline is added so the following line stays on its own.
    assert_eq!(
        call(
            &tools,
            "edit_file",
            json!({"path":"range.txt","start_line":2,"end_line":3,"replacement":"TWO\nTHREE"})
        )
        .await
        .unwrap(),
        "File edited. Lines 2-3 replaced."
    );
    assert_eq!(read(), "one\nTWO\nTHREE\nfour\nfive\n");
    // end_line defaults to start_line.
    assert_eq!(
        call(
            &tools,
            "edit_file",
            json!({"path":"range.txt","start_line":5,"replacement":"FIVE!"})
        )
        .await
        .unwrap(),
        "File edited. Line 5 replaced."
    );
    assert_eq!(read(), "one\nTWO\nTHREE\nfour\nFIVE!\n");
    // A target verifies the range before anything changes.
    assert_eq!(
        call(
            &tools,
            "edit_file",
            json!({"path":"range.txt","start_line":1,"end_line":2,"target":"one\nTWO\n","replacement":"1\n2\n"})
        )
        .await
        .unwrap(),
        "File edited. Lines 1-2 replaced."
    );
    assert_eq!(read(), "1\n2\nTHREE\nfour\nFIVE!\n");
    let error = call(
        &tools,
        "edit_file",
        json!({"path":"range.txt","start_line":3,"end_line":3,"target":"two","replacement":"x"}),
    )
    .await
    .unwrap_err()
    .to_string();
    assert!(error.contains("edit_file: lines 3-3 do not match target"), "{error}");
    // An empty replacement deletes the lines.
    assert_eq!(
        call(
            &tools,
            "edit_file",
            json!({"path":"range.txt","start_line":4,"end_line":5,"replacement":""})
        )
        .await
        .unwrap(),
        "File edited. Lines 4-5 replaced."
    );
    assert_eq!(read(), "1\n2\nTHREE\n");
    for args in [
        json!({"path":"range.txt","start_line":3,"end_line":2,"replacement":"x"}),
        json!({"path":"range.txt","start_line":3,"end_line":4,"replacement":"x"}),
        json!({"path":"range.txt","start_line":0,"replacement":"x"}),
        json!({"path":"range.txt","end_line":1,"replacement":"x"}),
        json!({"path":"range.txt","start_line":1}),
        json!({"path":"range.txt","start_line":1,"replacement":"x","edits":[{"target":"1","replacement":"y"}]}),
        json!({"path":"range.txt","start_line":1,"replacement":1}),
        json!({"path":"range.txt","start_line":"1","replacement":"x"}),
        json!({"path":"range.txt","start_line":1,"end_line":2.5,"replacement":"x"}),
    ] {
        let error = call(&tools, "edit_file", args.clone())
            .await
            .unwrap_err();
        assert!(error.to_string().contains("edit_file"), "{args}: {error}");
    }
    assert_eq!(read(), "1\n2\nTHREE\n");
    // A last line without a newline keeps it that way; CRLF files keep their endings.
    std::fs::write(&path, "a\nb").unwrap();
    call(
        &tools,
        "edit_file",
        json!({"path":"range.txt","start_line":2,"replacement":"B"}),
    )
    .await
    .unwrap();
    assert_eq!(read(), "a\nB");
    std::fs::write(&path, "a\r\nb\r\n").unwrap();
    call(
        &tools,
        "edit_file",
        json!({"path":"range.txt","start_line":1,"end_line":2,"replacement":"x\ny\n"}),
    )
    .await
    .unwrap();
    assert_eq!(read(), "x\r\ny\r\n");
    // The schema advertises the range as plain optional properties.
    let definition = tools
        .definitions()
        .into_iter()
        .find(|d| d["function"]["name"] == "edit_file")
        .unwrap();
    assert_eq!(definition["function"]["parameters"]["type"], "object");
    assert_eq!(
        definition["function"]["parameters"]["properties"]["start_line"],
        json!({"type":"integer","minimum":1})
    );
    assert_eq!(
        definition["function"]["parameters"]["properties"]["end_line"],
        json!({"type":"integer","minimum":1})
    );
    assert!(!definition.to_string().contains("oneOf"));
    assert!(!definition.to_string().contains("anyOf"));
}

#[test]
fn contract51_bounded_text_and_binary_spill() {
    let root = Root::new();
    let path = root.0.join("large.txt");
    for first in [0, 255, b'x'] {
        let mut data = vec![b'x'; super::SPILL_LIMIT + 8192];
        data[0] = first;
        std::fs::write(&path, &data).unwrap();
        let open = || std::fs::File::open(&path).unwrap();
        assert!(super::read_whole(open()).is_err());
        let spilled = super::numbered_lines(open(), 1, u64::MAX, true);
        assert_eq!(spilled.is_ok(), first == b'x');
        assert_eq!(std::fs::read(&path).unwrap(), data);
    }
    std::fs::write(&path, "中文🧰".repeat(500000)).unwrap();
    let s = super::numbered_lines(std::fs::File::open(&path).unwrap(), 1, u64::MAX, true).unwrap();
    assert!(!s.contains('�'));
}

#[tokio::test]
async fn read_file_outlines_long_files_by_default() {
    let root = Root::new();
    let tools = root.tools(false, false);
    let path = root.0.join("long.rs");
    let mut text = String::new();
    for number in 1..=450 {
        text.push_str(&match number {
            1 => "// crate".to_owned(),
            10 => "pub struct Config {".to_owned(),
            11 => "}".to_owned(),
            30 => "impl Config {".to_owned(),
            35 => "    fn new() -> Self {".to_owned(),
            100 => "def helper():".to_owned(),
            200 => "export function run() {".to_owned(),
            300 => "## Usage".to_owned(),
            301 => "#hashtag and #include <x.h> are not headings".to_owned(),
            _ => format!("    filler {number};"),
        });
        if number < 450 {
            text.push('\n');
        }
    }
    std::fs::write(&path, &text).unwrap();
    let outline = call(&tools, "read_file", json!({"path":"long.rs"}))
        .await
        .unwrap();
    assert!(
        outline.starts_with(
            "File has 450 lines (over 400): showing lines 1-60 and 6 declaration/heading lines. Read the part you need with start_line/end_line, or pass full=true for the whole file.\n"
        ),
        "{outline}"
    );
    assert!(outline.contains("\n1: // crate\n"), "{outline}");
    assert!(outline.contains("\n60:     filler 60;\n"), "{outline}");
    assert!(!outline.contains("61: "), "{outline}");
    assert!(!outline.contains("filler 61;"), "{outline}");
    assert!(
        outline.contains(
            "--- declaration and heading lines ---\n10: pub struct Config {\n30: impl Config {\n35:     fn new() -> Self {\n100: def helper():\n200: export function run() {\n300: ## Usage\n"
        ),
        "{outline}"
    );
    assert!(!outline.contains("301:"), "{outline}");
    // A range, or full=true, still reads the text itself.
    assert_eq!(
        call(
            &tools,
            "read_file",
            json!({"path":"long.rs","start_line":61,"end_line":62})
        )
        .await
        .unwrap(),
        "61:     filler 61;\n62:     filler 62;\n"
    );
    let full = call(&tools, "read_file", json!({"path":"long.rs","full":true}))
        .await
        .unwrap();
    assert!(full.starts_with("1: // crate\n"), "{full}");
    assert!(full.ends_with("450:     filler 450;\n"), "{full}");
    assert!(!full.contains("declaration"), "{full}");
    let tail = call(&tools, "read_file", json!({"path":"long.rs","start_line":449}))
        .await
        .unwrap();
    assert!(
        tail.starts_with("449:     filler 449;\n450:     filler 450;\n"),
        "{tail}"
    );
    // 400 lines is still read whole; 401 is outlined.
    std::fs::write(&path, "x\n".repeat(400)).unwrap();
    let whole = call(&tools, "read_file", json!({"path":"long.rs"}))
        .await
        .unwrap();
    assert!(whole.contains("\n400: x\n"), "{whole}");
    assert!(!whole.contains("File has"), "{whole}");
    std::fs::write(&path, "x\n".repeat(401)).unwrap();
    let brief = call(&tools, "read_file", json!({"path":"long.rs"}))
        .await
        .unwrap();
    assert!(brief.contains("File has 401 lines"), "{brief}");
    assert!(!brief.contains("401: "), "{brief}");
    // An outline stays small even for a file too big to read whole.
    std::fs::write(&path, format!("{}\n", "y".repeat(600)).repeat(450)).unwrap();
    let big = call(&tools, "read_file", json!({"path":"long.rs"}))
        .await
        .unwrap();
    assert!(big.contains("File has 450 lines"), "{big}");
    assert!(big.contains("1: yyyyyyyyyy"), "{big}");
    assert!(big.len() < 20_000, "{} bytes", big.len());
    let error = call(&tools, "read_file", json!({"path":"long.rs","full":true}))
        .await
        .unwrap_err();
    assert!(error.to_string().contains("limit"), "{error}");
    // `full` is a flag; the schema keeps a plain object shape.
    for args in [
        json!({"path":"long.rs","full":"yes"}),
        json!({"path":"long.rs","full":1}),
        json!({"path":"long.rs","full":null}),
    ] {
        let error = call(&tools, "read_file", args.clone())
            .await
            .unwrap_err();
        assert!(
            error.to_string().contains("read_file: full must be a boolean"),
            "{args}: {error}"
        );
    }
    let definition = tools
        .definitions()
        .into_iter()
        .find(|d| d["function"]["name"] == "read_file")
        .unwrap();
    assert_eq!(definition["function"]["parameters"]["type"], "object");
    assert_eq!(
        definition["function"]["parameters"]["properties"]["full"],
        json!({"type":"boolean"})
    );
    assert_eq!(
        definition["function"]["parameters"]["required"],
        json!(["path"])
    );
    assert!(!definition.to_string().contains("oneOf"));
    assert!(!definition.to_string().contains("anyOf"));
}

#[tokio::test]
async fn read_file_ranges_are_numbered() {
    let root = Root::new();
    let tools = root.tools(false, false);
    // `1: ` + the long line + `\n` + `2: tail\n` numbers to exactly FILE_LIMIT bytes.
    std::fs::write(
        root.0.join("long"),
        format!("{}\ntail", "a".repeat(FILE_LIMIT - 12)),
    )
    .unwrap();
    assert_eq!(
        call(&tools, "read_file", json!({"path":"long"}))
            .await
            .unwrap()
            .len(),
        FILE_LIMIT
    );
    assert_eq!(
        call(&tools, "read_file", json!({"path":"long","start_line":2}))
            .await
            .unwrap(),
        "2: tail\n"
    );
    // One more byte than the limit is refused whole, yet its tail stays readable.
    std::fs::write(
        root.0.join("over"),
        format!("{}\ntail", "a".repeat(FILE_LIMIT - 11)),
    )
    .unwrap();
    assert!(
        call(&tools, "read_file", json!({"path":"over"}))
            .await
            .is_err()
    );
    assert_eq!(
        call(&tools, "read_file", json!({"path":"over","start_line":2}))
            .await
            .unwrap(),
        "2: tail\n"
    );
    std::fs::write(root.0.join("lines.txt"), "one\ntwo\nthree\nfour\n").unwrap();
    std::fs::write(root.0.join("bare.txt"), "a\nb").unwrap();
    std::fs::write(root.0.join("empty.txt"), "").unwrap();
    // A whole-file read is numbered just like a range.
    assert_eq!(
        call(&tools, "read_file", json!({"path":"lines.txt"}))
            .await
            .unwrap(),
        "1: one\n2: two\n3: three\n4: four\n"
    );
    assert_eq!(
        call(&tools, "read_file", json!({"path":"bare.txt"}))
            .await
            .unwrap(),
        "1: a\n2: b\n"
    );
    assert_eq!(
        call(&tools, "read_file", json!({"path":"empty.txt"}))
            .await
            .unwrap(),
        ""
    );
    assert_eq!(
        call(
            &tools,
            "read_file",
            json!({"path":"lines.txt", "start_line":2})
        )
        .await
        .unwrap(),
        "2: two\n3: three\n4: four\n"
    );
    assert_eq!(
        call(
            &tools,
            "read_file",
            json!({"path":"lines.txt", "end_line":2})
        )
        .await
        .unwrap(),
        "1: one\n2: two\n"
    );
    assert_eq!(
        call(
            &tools,
            "read_file",
            json!({"path":"lines.txt", "start_line":2, "end_line":3})
        )
        .await
        .unwrap(),
        "2: two\n3: three\n"
    );
    assert_eq!(
        call(
            &tools,
            "read_file",
            json!({"path":"lines.txt", "start_line":2, "end_line":2})
        )
        .await
        .unwrap(),
        "2: two\n"
    );
    assert_eq!(
        call(
            &tools,
            "read_file",
            json!({"path":"lines.txt", "start_line":9})
        )
        .await
        .unwrap(),
        ""
    );
    assert_eq!(
        call(
            &tools,
            "read_file",
            json!({"path":"bare.txt", "end_line":9})
        )
        .await
        .unwrap(),
        "1: a\n2: b\n"
    );
    assert_eq!(
        call(
            &tools,
            "read_file",
            json!({"path":"empty.txt", "start_line":1})
        )
        .await
        .unwrap(),
        ""
    );
    for args in [
        json!({"path":"lines.txt", "start_line":0}),
        json!({"path":"lines.txt", "end_line":-1}),
        json!({"path":"lines.txt", "end_line":1.5}),
        json!({"path":"lines.txt", "start_line":"1"}),
        json!({"path":"lines.txt", "start_line":null}),
        json!({"path":"lines.txt", "start_line":3, "end_line":2}),
    ] {
        let error = call(&tools, "read_file", args.clone()).await.unwrap_err();
        assert!(error.to_string().contains("read_file"), "{args}: {error}");
    }
    let error = call(
        &tools,
        "read_file",
        json!({"path":"missing.txt", "start_line":1}),
    )
    .await
    .unwrap_err();
    assert!(error.to_string().contains("exist"), "{error}");
}

#[tokio::test]
async fn write_file_gives_non_ascii_ps1_scripts_a_utf8_bom_for_powershell_5_1() {
    let root = Root::new();
    let tools = root.tools(true, false);
    call(&tools, "write_file", json!({"path":"Install.PS1","content":"Write-Host '安装完成'\n"})).await.unwrap();
    assert_eq!(
        std::fs::read(root.0.join("Install.PS1")).unwrap(),
        b"\xEF\xBB\xBFWrite-Host '\xE5\xAE\x89\xE8\xA3\x85\xE5\xAE\x8C\xE6\x88\x90'\n"
    );
    // Plain ASCII, other extensions and a script that already carries one are left alone.
    for (path, content) in [("ascii.ps1", "Write-Host 'ok'\n"), ("notes.txt", "安装完成\n"), ("bom.ps1", "\u{feff}Write-Host '完成'\n")] {
        call(&tools, "write_file", json!({"path":path,"content":content})).await.unwrap();
        assert_eq!(std::fs::read_to_string(root.0.join(path)).unwrap(), content, "{path}");
    }
}

#[tokio::test]
async fn write_file_creates_missing_directories_without_following_links() {
    let root = Root::new();
    let outside = Root::new();
    symlink(&outside.0, root.0.join("escape")).unwrap();
    symlink(root.0.join("real"), root.0.join("alias")).unwrap();
    let tools = root.tools(true, false);
    call(
        &tools,
        "write_file",
        json!({"path":"a/b/c.txt","content":"deep"}),
    )
    .await
    .unwrap();
    assert_eq!(
        std::fs::read_to_string(root.0.join("a/b/c.txt")).unwrap(),
        "deep"
    );
    let mode = std::fs::metadata(root.0.join("a/b"))
        .unwrap()
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(mode & 0o700, 0o700, "{mode:o}");
    assert_eq!(
        call(&tools, "list_dir", json!({"path":"a"})).await.unwrap(),
        "[\"b\"]"
    );
    call(
        &tools,
        "write_file",
        json!({"path":"a/b/./d.txt","content":"dot"}),
    )
    .await
    .unwrap();
    assert!(root.0.join("a/b/d.txt").is_file());
    for path in ["escape/new/x.txt", "alias/x.txt", "a/b/c.txt/x.txt"] {
        assert!(
            call(&tools, "write_file", json!({"path":path,"content":"x"}))
                .await
                .is_err(),
            "{path}"
        );
    }
    assert_eq!(std::fs::read_dir(&outside.0).unwrap().count(), 0);
    assert!(
        std::fs::symlink_metadata(root.0.join("alias"))
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert!(!root.0.join("real").exists());
    assert!(
        call(
            &tools,
            "write_file",
            json!({"path":"skipped/dir/file","content":"a".repeat(WRITE_LIMIT + 1)})
        )
        .await
        .is_err()
    );
    assert!(!root.0.join("skipped").exists());
    std::fs::set_permissions(root.0.join("a/b/c.txt"), PermissionsExt::from_mode(0o600))
        .unwrap();
    call(
        &tools,
        "write_file",
        json!({"path":"a/b/c.txt","content":"again"}),
    )
    .await
    .unwrap();
    assert_eq!(
        std::fs::metadata(root.0.join("a/b/c.txt"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o600
    );
    assert_eq!(
        std::fs::metadata(root.0.join("a/b/d.txt"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o644
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn writes_also_work_on_a_multi_thread_runtime() {
    let root = Root::new();
    let tools = root.tools(true, false);
    call(
        &tools,
        "write_file",
        json!({"path":"deep/dir/file","content":"one two"}),
    )
    .await
    .unwrap();
    call(
        &tools,
        "edit_file",
        json!({"path":"deep/dir/file","target":"two","replacement":"three"}),
    )
    .await
    .unwrap();
    assert_eq!(
        call(
            &tools,
            "read_file",
            json!({"path":"deep/dir/file","start_line":1})
        )
        .await
        .unwrap(),
        "1: one three\n"
    );
    assert_eq!(find(&tools, "deep/**").await, list(&["deep/dir/file"]));
}

#[tokio::test]
async fn concurrent_edits_preserve_both_replacements() {
    let root = Root::new();
    let tools = root.tools(true, false);
    let path = root.0.join("shared");
    std::fs::write(&path, format!("left{}right", " ".repeat(500_000))).unwrap();
    let edit = |target: &str| {
        call(
            &tools,
            "edit_file",
            json!({"path":"shared","target":target,"replacement":target.to_uppercase()}),
        )
    };
    tokio::try_join!(edit("left"), edit("right")).unwrap();
    assert_eq!(
        std::fs::read_to_string(path).unwrap(),
        format!("LEFT{}RIGHT", " ".repeat(500_000))
    );
}

#[tokio::test]
async fn fs_p1_048_edit_file_matches_first_line_and_preserves_bom() {
    let root = Root::new();
    let tools = root.tools(true, false);
    let path = root.0.join("bom.txt");
    std::fs::write(&path, "\u{feff}first line\nsecond line\n").unwrap();
    assert_eq!(
        call(
            &tools,
            "edit_file",
            json!({"path":"bom.txt","target":"first line","replacement":"changed line"}),
        )
        .await
        .unwrap(),
        "File edited."
    );
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        "\u{feff}changed line\nsecond line\n"
    );
    // A target and replacement copied from read_file carry the BOM too; it stays one BOM.
    assert_eq!(
        call(
            &tools,
            "edit_file",
            json!({"path":"bom.txt","target":"\u{feff}changed line","replacement":"\u{feff}copied line"}),
        )
        .await
        .unwrap(),
        "File edited."
    );
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        "\u{feff}copied line\nsecond line\n"
    );
    assert_eq!(
        call(
            &tools,
            "edit_file",
            json!({"path":"bom.txt","start_line":1,"end_line":1,"target":"copied line","replacement":"range line"}),
        )
        .await
        .unwrap(),
        "File edited. Line 1 replaced."
    );
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        "\u{feff}range line\nsecond line\n"
    );
}

#[tokio::test]
async fn fs_p1_048_return_literal_bom_line_two_edit() {
    let root = Root::new();
    let tools = root.tools(true, false);
    let path = root.0.join("literal.txt");
    std::fs::write(&path, "\u{feff}header\n\u{feff}needle\nneedle\n").unwrap();
    assert_eq!(
        call(
            &tools,
            "edit_file",
            json!({"path":"literal.txt","target":"\u{feff}needle","replacement":"\u{feff}found"}),
        )
        .await
        .unwrap(),
        "File edited."
    );
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        "\u{feff}header\n\u{feff}found\nneedle\n"
    );
    assert_eq!(
        call(
            &tools,
            "edit_file",
            json!({"path":"literal.txt","start_line":2,"end_line":2,"target":"\u{feff}found","replacement":"\u{feff}line two"}),
        )
        .await
        .unwrap(),
        "File edited. Line 2 replaced."
    );
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        "\u{feff}header\n\u{feff}line two\nneedle\n"
    );
    let insert = root.0.join("insert.txt");
    std::fs::write(&insert, "\u{feff}header\nsecond\nthird\n").unwrap();
    assert_eq!(
        call(
            &tools,
            "edit_file",
            json!({"path":"insert.txt","target":"second","replacement":"\u{feff}second"}),
        )
        .await
        .unwrap(),
        "File edited."
    );
    assert_eq!(
        std::fs::read_to_string(&insert).unwrap(),
        "\u{feff}header\n\u{feff}second\nthird\n"
    );
    assert_eq!(
        call(
            &tools,
            "edit_file",
            json!({"path":"insert.txt","start_line":3,"end_line":3,"target":"third","replacement":"\u{feff}third"}),
        )
        .await
        .unwrap(),
        "File edited. Line 3 replaced."
    );
    assert_eq!(
        std::fs::read_to_string(&insert).unwrap(),
        "\u{feff}header\n\u{feff}second\n\u{feff}third\n"
    );
}

#[tokio::test]
async fn fs_p1_048_return_edit_ambiguity() {
    let root = Root::new();
    let tools = root.tools(true, false);
    let path = root.0.join("ambiguous.txt");
    let original = "\u{feff}needle\n\u{feff}needle\n";
    std::fs::write(&path, original).unwrap();
    let error = call(
        &tools,
        "edit_file",
        json!({"path":"ambiguous.txt","target":"\u{feff}needle","replacement":"changed"}),
    )
    .await
    .unwrap_err()
    .to_string();
    assert!(error.contains("ambiguous"), "{error}");
    assert!(error.contains("start_line/end_line"), "{error}");
    assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
    // Explicit range picks the literal second line.
    assert_eq!(
        call(
            &tools,
            "edit_file",
            json!({"path":"ambiguous.txt","start_line":2,"end_line":2,"target":"\u{feff}needle","replacement":"\u{feff}second"}),
        )
        .await
        .unwrap(),
        "File edited. Line 2 replaced."
    );
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        "\u{feff}needle\n\u{feff}second\n"
    );
    // Explicit range picks the first line's copied marker too.
    std::fs::write(&path, original).unwrap();
    assert_eq!(
        call(
            &tools,
            "edit_file",
            json!({"path":"ambiguous.txt","start_line":1,"end_line":1,"target":"\u{feff}needle","replacement":"\u{feff}first"}),
        )
        .await
        .unwrap(),
        "File edited. Line 1 replaced."
    );
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        "\u{feff}first\n\u{feff}needle\n"
    );
}

#[tokio::test]
async fn fs_p1_048_return_edit_ambiguity_line3() {
    let root = Root::new();
    let tools = root.tools(true, false);
    let path = root.0.join("ambiguous-line3.txt");
    let original = "\u{feff}needle\nneedle\n\u{feff}needle\n";
    std::fs::write(&path, original).unwrap();
    let error = call(
        &tools,
        "edit_file",
        json!({"path":"ambiguous-line3.txt","target":"\u{feff}needle","replacement":"changed"}),
    )
    .await
    .unwrap_err()
    .to_string();
    assert!(error.contains("ambiguous"), "{error}");
    assert!(error.contains("start_line/end_line"), "{error}");
    assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
}

#[tokio::test]
async fn fs_p1_048_return_tolerant_first_line_bom() {
    let root = Root::new();
    let tools = root.tools(true, false);
    let path = root.0.join("tolerant-bom.txt");
    std::fs::write(&path, "\u{feff}a  b\na  b\n").unwrap();
    let out = call(
        &tools,
        "edit_file",
        json!({"path":"tolerant-bom.txt","target":"\u{feff}a b","replacement":"\u{feff}a b!"}),
    )
    .await
    .unwrap();
    assert!(out.contains("已按空白容错匹配"), "{out}");
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        "\u{feff}a b!\na  b\n"
    );
}

#[tokio::test]
async fn fs_p1_048_return_edit_multiple_tolerant_literal_bom() {
    let root = Root::new();
    let tools = root.tools(true, false);
    let path = root.0.join("multiple-tolerant.txt");
    let original = "\u{feff}a  b\n\u{feff}a   b\n\u{feff}a    b\n";
    std::fs::write(&path, original).unwrap();
    let error = call(
        &tools,
        "edit_file",
        json!({"path":"multiple-tolerant.txt","target":"\u{feff}a b","replacement":"\u{feff}a b!"}),
    )
    .await
    .unwrap_err()
    .to_string();
    assert!(error.contains("ambiguous"), "{error}");
    assert!(error.contains("start_line/end_line"), "{error}");
    assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
    // Without literal U+FEFF alternatives, the copied BOM still matches line 1.
    std::fs::write(&path, "\u{feff}a  b\nother\n").unwrap();
    let out = call(
        &tools,
        "edit_file",
        json!({"path":"multiple-tolerant.txt","target":"\u{feff}a b","replacement":"\u{feff}a b!"}),
    )
    .await
    .unwrap();
    assert!(out.contains("已按空白容错匹配"), "{out}");
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        "\u{feff}a b!\nother\n"
    );
}

#[tokio::test]
async fn edit_file_is_exact_and_all_or_nothing() {
    let root = Root::new();
    let path = root.0.join("code.rs");
    std::fs::write(&path, "alpha beta alpha\n").unwrap();
    std::fs::set_permissions(&path, PermissionsExt::from_mode(0o640)).unwrap();
    let tools = root.tools(true, false);
    let edit = |args: Value| call(&tools, "edit_file", args);
    assert_eq!(
        edit(json!({"path":"code.rs","target":"beta","replacement":"gamma"}))
            .await
            .unwrap(),
        "File edited."
    );
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        "alpha gamma alpha\n"
    );
    assert_eq!(
        std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
        0o640
    );
    let error = edit(json!({"path":"code.rs","target":"alpha","replacement":"x"}))
        .await
        .unwrap_err();
    assert!(error.to_string().contains("2 times"), "{error}");
    let error = edit(json!({"path":"code.rs","target":"Alpha","replacement":"x"}))
        .await
        .unwrap_err();
    assert!(error.to_string().contains("0 times"), "{error}");
    assert_eq!(
        edit(json!({"path":"code.rs","edits":[{"target":"alpha gamma","replacement":"first"},{"target":"alpha","replacement":"second"}]}))
            .await
            .unwrap(),
        "File edited."
    );
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "first second\n");
    let before = std::fs::read_to_string(&path).unwrap();
    assert!(edit(json!({"path":"code.rs","edits":[{"target":"first","replacement":"aaa"},{"target":"aa","replacement":"b"}]})).await.is_err());
    assert_eq!(std::fs::read_to_string(&path).unwrap(), before);
    let error = edit(json!({"path":"code.rs","edits":[{"target":"first","replacement":"1"},{"target":"missing","replacement":"2"}]}))
        .await
        .unwrap_err();
    assert!(error.to_string().contains("edit 2"), "{error}");
    assert_eq!(std::fs::read_to_string(&path).unwrap(), before);
    assert_eq!(
        edit(json!({"path":"code.rs","target":" ","replacement":""}))
            .await
            .unwrap(),
        "File edited."
    );
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "firstsecond\n");
    for args in [
        json!({"path":"code.rs"}),
        json!({"path":"code.rs","target":"a"}),
        json!({"path":"code.rs","target":"a","replacement":"b","edits":[{"target":"c","replacement":"d"}]}),
        json!({"path":"code.rs","target":"","replacement":"b"}),
        json!({"path":"code.rs","edits":[]}),
        json!({"path":"code.rs","edits":[{"target":"first"}]}),
        json!({"path":"code.rs","edits":[{"target":"","replacement":"b"}]}),
        json!({"path":"code.rs","edits":"x"}),
        json!({"path":"code.rs","target":"first","replacement":1}),
    ] {
        let error = edit(args.clone()).await.unwrap_err();
        assert!(error.to_string().contains("edit_file"), "{args}: {error}");
    }
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "firstsecond\n");
    assert!(
        edit(json!({"path":"nope/x.rs","target":"a","replacement":"b"}))
            .await
            .is_err()
    );
    assert!(!root.0.join("nope").exists());
    let outside = Root::new();
    std::fs::write(outside.0.join("secret"), "keep me\n").unwrap();
    symlink(outside.0.join("secret"), root.0.join("link.rs")).unwrap();
    std::fs::hard_link(outside.0.join("secret"), root.0.join("hard.rs")).unwrap();
    for path in ["link.rs", "hard.rs"] {
        assert!(
            edit(json!({"path":path,"target":"keep","replacement":"lost"}))
                .await
                .is_err(),
            "{path}"
        );
    }
    assert_eq!(
        std::fs::read_to_string(outside.0.join("secret")).unwrap(),
        "keep me\n"
    );
    let error = call(
        &root.tools(false, false),
        "edit_file",
        json!({"path":"code.rs","target":"first","replacement":"never"}),
    )
    .await
    .unwrap_err();
    assert!(error.to_string().contains("permission"), "{error}");
    let full = format!("{}MARKER", "x".repeat(WRITE_LIMIT - 100));
    std::fs::write(&path, &full).unwrap();
    let error = edit(json!({"path":"code.rs","target":"MARKER","replacement":"y".repeat(200)}))
        .await
        .unwrap_err();
    assert!(error.to_string().contains("limit"), "{error}");
    assert_eq!(std::fs::read_to_string(&path).unwrap(), full);
    std::fs::write(&path, "b".repeat(WRITE_LIMIT + 1)).unwrap();
    let error = edit(json!({"path":"code.rs","target":"c","replacement":"d"}))
        .await
        .unwrap_err();
    assert!(error.to_string().contains("limit"), "{error}");
    let mut left: Vec<_> = std::fs::read_dir(&root.0)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    left.sort();
    assert_eq!(
        left,
        ["code.rs", "hard.rs", "link.rs"],
        "temporary files left behind"
    );
}

#[tokio::test]
async fn find_files_matches_sorted_and_skips_unsafe_trees() {
    let root = Root::new();
    tree(&root);
    let tools = root.tools(false, false);
    let sources = list(&[
        "build.rs",
        "src/lib.rs",
        "src/main.rs",
        "src/nested/util.rs",
    ]);
    let under_src = list(&[
        "src/lib.rs",
        "src/main.rs",
        "src/nested/util.rs",
        "src/notes.txt",
    ]);
    assert_eq!(find(&tools, "*.rs").await, sources);
    assert_eq!(find(&tools, "**/*.rs").await, sources);
    assert_eq!(find(&tools, "?ain.rs").await, list(&["src/main.rs"]));
    assert_eq!(
        find(&tools, "src/*.rs").await,
        list(&["src/lib.rs", "src/main.rs"])
    );
    assert_eq!(
        find(&tools, "src/**/*.rs").await,
        list(&["src/lib.rs", "src/main.rs", "src/nested/util.rs"])
    );
    assert_eq!(find(&tools, "src/**").await, under_src);
    assert_eq!(
        find(&tools, "**").await,
        list(&[
            "Cargo.toml",
            "bin.dat",
            "build.rs",
            "docs/readme.md",
            "src/lib.rs",
            "src/main.rs",
            "src/nested/util.rs",
            "src/notes.txt"
        ])
    );
    assert_eq!(find(&tools, "**/*.md").await, list(&["docs/readme.md"]));
    assert_eq!(find(&tools, "*.toml").await, list(&["Cargo.toml"]));
    assert_eq!(find(&tools, "main").await, list(&["src/main.rs"]));
    assert_eq!(find(&tools, "readme").await, list(&["docs/readme.md"]));
    assert_eq!(find(&tools, "src/").await, under_src);
    assert_eq!(
        find(&tools, "nested/util").await,
        list(&["src/nested/util.rs"])
    );
    assert_eq!(find(&tools, "bin").await, list(&["bin.dat"]));
    for hidden in [
        "config",
        "hidden",
        "built",
        "debug",
        "node_modules",
        "link",
        "linked",
        "hard",
        "no-such-file",
    ] {
        assert_eq!(find(&tools, hidden).await, list(&[]), "{hidden}");
    }
    for args in [
        json!({"pattern":""}),
        json!({"pattern":"x","path":1}),
        json!({"query":"x"}),
        json!({"pattern":1}),
    ] {
        let error = call(&tools, "find_files", args.clone()).await.unwrap_err();
        assert!(error.to_string().contains("find_files"), "{args}: {error}");
    }
}

#[tokio::test]
async fn symbol_search_keeps_definitions_ahead_of_many_callers() {
    let root = Root::new();
    std::fs::write(root.0.join("a.py"), "scan_all()\nscan()\n".repeat(60)).unwrap();
    std::fs::write(root.0.join("z.rs"), "pub(crate) async fn scan() {}\n").unwrap();
    let tools = root.tools(false, false);
    let hits = grep(&tools, json!({"query":"scan","symbol":true})).await;
    assert!(hits.starts_with("Likely declarations:\nz.rs:1: pub(crate) async fn scan()"));
    assert!(hits.contains("References:\n") && hits.contains("20 more matches"));
    assert!(!hits.contains("scan_all"));
    assert!(call(&tools, "grep_search", json!({"query":"s.*","symbol":true})).await.is_err());
}

#[tokio::test]
async fn grep_search_reports_lines_and_skips_unsafe_files() {
    let root = Root::new();
    for dir in SKIPPED_NAMES {
        std::fs::create_dir_all(root.0.join("nested").join(dir)).unwrap();
        let path = format!("nested/{dir}/skip.txt");
        std::fs::write(root.0.join(&path), "excluded").unwrap();
        // The search's own policy names the tree it never enters instead of
        // answering "No matches." for a search that did not happen.
        assert_eq!(
            grep(
                &root.tools(false, false),
                json!({"query":"excluded","path":path})
            )
            .await,
            format!("Not searching \"{path}\": the search never enters {dir}.")
        );
    }
    tree(&root);
    std::fs::write(root.0.join("big.log"), vec![b'z'; WRITE_LIMIT + 1]).unwrap();
    std::fs::write(root.0.join("edge.txt"), "fn first\nfn second\r\nlast fn").unwrap();
    let tools = root.tools(false, false);
    let hits = concat!(
        "build.rs:1: fn build() {}\n",
        "edge.txt:1: fn first\n",
        "edge.txt:2: fn second\n",
        "src/lib.rs:1: pub fn library() {}\n",
        "src/main.rs:1: fn main() {}\n",
        "src/main.rs:2: fn helper() {}\n",
        "src/nested/util.rs:1: fn util() {}\n",
    );
    let note = format!(
        "[skipped 1 files larger than {} MiB]\n",
        WRITE_LIMIT / (1024 * 1024)
    );
    assert_eq!(
        grep(&tools, json!({"query":"fn "})).await,
        format!("{hits}{note}")
    );
    let bare = hits.replacen(
        "edge.txt:2: fn second\n",
        "edge.txt:2: fn second\nedge.txt:3: last fn\n",
        1,
    );
    assert_eq!(
        grep(&tools, json!({"query":"fn"})).await,
        format!("{bare}{note}")
    );
    assert_eq!(
        grep(&tools, json!({"query":"fn ","path":"src"})).await,
        "src/lib.rs:1: pub fn library() {}\nsrc/main.rs:1: fn main() {}\nsrc/main.rs:2: fn helper() {}\nsrc/nested/util.rs:1: fn util() {}\n"
    );
    assert_eq!(
        grep(&tools, json!({"query":"fn ","path":"./src/nested"})).await,
        "src/nested/util.rs:1: fn util() {}\n"
    );
    assert_eq!(
        grep(&tools, json!({"query":"fn ","path":"src/main.rs"})).await,
        "src/main.rs:1: fn main() {}\nsrc/main.rs:2: fn helper() {}\n"
    );
    assert_eq!(grep(&tools, json!({"query":"LIBRARY"})).await, note.clone());
    assert_eq!(
        grep(&tools, json!({"query":"LIBRARY","path":"src"})).await,
        "No matches."
    );
    assert_eq!(
        grep(&tools, json!({"query":"LiBrArY","case_insensitive":true})).await,
        format!("src/lib.rs:1: pub fn library() {{}}\n{note}")
    );
    assert_eq!(
        grep(
            &tools,
            json!({"query":"fn ","case_insensitive":true,"path":"src/main.rs"})
        )
        .await,
        "src/main.rs:1: fn main() {}\nsrc/main.rs:2: fn helper() {}\n"
    );
    for hidden in ["hidden", "built", "js(", "linked", "binary", "zzzz"] {
        assert_eq!(
            grep(&tools, json!({"query": hidden})).await,
            note,
            "{hidden}"
        );
    }
    for args in [
        json!({"query":""}),
        json!({"query":"fn","case_insensitive":"true"}),
        json!({"query":"fn","path":1}),
        json!({"query":"fn","pattern":"x"}),
        json!({"fn":"fn"}),
    ] {
        let error = call(&tools, "grep_search", args.clone()).await.unwrap_err();
        assert!(error.to_string().contains("grep_search"), "{args}: {error}");
    }
}

#[tokio::test]
async fn grep_search_truncates_floods_instead_of_failing() {
    let root = Root::new();
    std::fs::create_dir_all(root.0.join("d")).unwrap();
    // 100 files x 10 matches = 1000 matches; one line is longer than the line cap.
    for file in 0..100 {
        let text: String = (0..10)
            .map(|line| {
                if (file, line) == (0, 0) {
                    format!("needle {}\n", "y".repeat(1000))
                } else {
                    format!("needle hit {line}\n")
                }
            })
            .collect();
        std::fs::write(root.0.join("d").join(format!("f{file:03}.txt")), text).unwrap();
    }
    // 200 matches whose full lines alone would overflow OUTPUT_LIMIT.
    std::fs::write(
        root.0.join("wide.txt"),
        format!("wide {}\n", "z".repeat(500)).repeat(200),
    )
    .unwrap();
    let tools = root.tools(false, false);
    let hits = grep(&tools, json!({"query":"needle"})).await;
    let kept: Vec<&str> = hits.lines().filter(|line| line.starts_with("d/f")).collect();
    assert_eq!(kept.len(), GREP_MAX_LINES, "{hits}");
    let files: std::collections::BTreeSet<&str> =
        kept.iter().map(|line| line.split(':').next().unwrap()).collect();
    assert!(files.len() <= GREP_MAX_FILES, "{hits}");
    assert!(
        hits.contains(&format!(
            "showing {GREP_MAX_LINES} of 1000 matches; {} omitted",
            1000 - GREP_MAX_LINES
        )),
        "{hits}"
    );
    assert_eq!(hits.lines().filter(|line| line.starts_with("  d/")).count(), GREP_FILE_SUMMARY);
    assert!(hits.contains("Narrow the search"), "{hits}");
    assert!(hits.len() <= OUTPUT_LIMIT);
    let single = grep(&tools, json!({"query":"needle","path":"d/f000.txt"})).await;
    assert_eq!(single.lines().count(), 10, "{single}");
    let long = single.lines().next().unwrap();
    assert!(
        long.ends_with('…') && long.chars().count() == "d/f000.txt:1: ".len() + GREP_LINE_CHARS + 1,
        "{long}"
    );
    let wide = grep(&tools, json!({"query":"wide","path":"wide.txt"})).await;
    assert!(wide.contains("of 200 matches;") && wide.contains("omitted"), "{wide}");
    assert!(wide.lines().filter(|line| line.starts_with("wide.txt:")).count() < 200);
    assert!(wide.len() <= OUTPUT_LIMIT);
    let fitted = fit_output("a\n".repeat(OUTPUT_LIMIT));
    assert!(fitted.len() <= OUTPUT_LIMIT && fitted.ends_with("size limit]\n"));
}

#[tokio::test]
async fn grep_search_matches_regex_and_falls_back_to_literal() {
    let root = Root::new();
    std::fs::write(
        root.0.join("words.txt"),
        "foo one\nbar two\nbaz three\nfoobar\n",
    )
    .unwrap();
    std::fs::write(
        root.0.join("code.rs"),
        "fn alpha() {}\nfn beta() {}\nfn alpha_beta() {}\n",
    )
    .unwrap();
    std::fs::write(
        root.0.join("meta.txt"),
        "axb\na.b\nready(\nacb\n",
    )
    .unwrap();
    let tools = root.tools(false, false);
    // A query that compiles is a regular expression: alternation and the dot.
    assert_eq!(
        grep(&tools, json!({"query":"foo|bar"})).await,
        "words.txt:1: foo one\nwords.txt:2: bar two\nwords.txt:4: foobar\n"
    );
    assert_eq!(
        grep(&tools, json!({"query":"^fn (alpha|beta)\\(\\)", "path":"code.rs"})).await,
        "code.rs:1: fn alpha() {}\ncode.rs:2: fn beta() {}\n"
    );
    assert_eq!(
        grep(&tools, json!({"query":"a.b","path":"meta.txt"})).await,
        "meta.txt:1: axb\nmeta.txt:2: a.b\nmeta.txt:4: acb\n"
    );
    assert_eq!(
        grep(&tools, json!({"query":"FOO|BAR","case_insensitive":true})).await,
        "words.txt:1: foo one\nwords.txt:2: bar two\nwords.txt:4: foobar\n"
    );
    // `regex: false` searches for the very same text literally.
    assert_eq!(
        grep(&tools, json!({"query":"foo|bar","regex":false})).await,
        "No matches."
    );
    assert_eq!(
        grep(&tools, json!({"query":"a.b","path":"meta.txt","regex":false})).await,
        "meta.txt:2: a.b\n"
    );
    // A query that does not compile is searched for literally instead of failing,
    // whether regex was left on by default or set explicitly.
    for args in [
        json!({"query":"ready("}),
        json!({"query":"ready(","regex":true}),
        json!({"query":"ready(","regex":false}),
    ] {
        assert_eq!(
            grep(&tools, args.clone()).await,
            "meta.txt:3: ready(\n",
            "{args}"
        );
    }
    assert_eq!(
        grep(&tools, json!({"query":"[a-"})).await,
        "No matches."
    );
    for args in [
        json!({"query":"fn","regex":"true"}),
        json!({"query":"fn","regexp":true}),
    ] {
        let error = call(&tools, "grep_search", args.clone())
            .await
            .unwrap_err();
        assert!(error.to_string().contains("grep_search"), "{args}: {error}");
    }
}

#[tokio::test]
async fn searches_are_bounded_in_output_and_depth() {
    let root = Root::new();
    let tools = root.tools(false, false);
    for index in 0..1500 {
        std::fs::write(root.0.join(format!("f{index:04}{}", "x".repeat(48))), "").unwrap();
    }
    let partial = find(&tools, "f").await;
    assert!(partial.len() <= crate::engine::TOOL_BYTES);
    let (list, notes) = partial.split_once('\n').unwrap();
    let paths: Vec<String> = serde_json::from_str(list).unwrap();
    assert!((1..1500).contains(&paths.len()));
    assert!(notes.contains("listing exceeds output limit") && !notes.contains("search stopped"));
    assert_eq!(
        find(&tools, "f0001").await,
        json!([format!("f0001{}", "x".repeat(48))]).to_string()
    );
    let mut many = String::new();
    for _ in 0..2000 {
        many.push_str(&format!("{} needle\n", "y".repeat(40)));
    }
    std::fs::write(root.0.join("many.txt"), many).unwrap();
    // Too many matches are truncated and summarised, never an error.
    let hits = grep(&tools, json!({"query":"needle"})).await;
    assert!(hits.len() <= OUTPUT_LIMIT, "{}", hits.len());
    assert!(
        hits.contains(&format!(
            "showing {GREP_MAX_LINES} of 2000 matches; {} omitted",
            2000 - GREP_MAX_LINES
        )),
        "{hits}"
    );
    let mut deep = root.0.clone();
    for _ in 0..DEPTH_LIMIT + 2 {
        deep.push("d");
        std::fs::create_dir(&deep).unwrap();
    }
    std::fs::write(deep.join("deep.txt"), "bottom").unwrap();
    for (name, args) in [
        ("find_files", json!({"pattern":"deep"})),
        ("grep_search", json!({"query":"bottom"})),
    ] {
        let error = call(&tools, name, args).await.unwrap_err();
        assert!(error.to_string().contains("depth"), "{name}: {error}");
    }
}

#[tokio::test]
async fn searches_report_a_stopped_walk_instead_of_failing() {
    let root = Root::new();
    // Just over the entry bound; a handful of names carry the find pattern, and
    // every file carries the grep query, so both tools hit wherever the directory
    // order put the files.
    for index in 0..SCAN_LIMIT + 20 {
        let hit = index % 10_000 == 0;
        let name = format!("{}{index:05}{}", if hit { "hit" } else { "f" }, ".txt");
        std::fs::write(root.0.join(name), "needle\n").unwrap();
    }
    let tools = root.tools(false, false);
    // The walk stops at the bound, delivers what it saw and records why.
    let (mut visited, mut budget) = (0usize, Budget::default());
    walk(
        &open_absolute_dir(&root.0).unwrap(),
        "",
        0,
        &mut budget,
        &mut |_, _, _| {
            visited += 1;
            Ok(())
        },
    )
    .unwrap();
    assert!(budget.stopped, "the bound must stop the walk");
    assert_eq!(budget.entries, SCAN_LIMIT + 1);
    assert_eq!(visited, SCAN_LIMIT);
    assert_eq!(
        budget.notes("x"),
        format!("[search stopped at the {SCAN_LIMIT}-entry limit; this result is partial, x]\n")
    );
    // Neither tool fails with the bare limit any more; each answers with what was
    // found and says the answer is partial.
    let found = call(&tools, "find_files", json!({"pattern":"hit"})).await.unwrap();
    let broad = call(&tools, "find_files", json!({"pattern":"*"})).await.unwrap();
    assert!(broad.len() <= crate::engine::TOOL_BYTES && broad.contains("listing exceeds output limit") && broad.contains("search stopped"));
    let kept: Vec<String> = serde_json::from_str(broad.lines().next().unwrap()).unwrap();
    assert!(!kept.is_empty());
    let (list, note) = found.split_once("\n[").expect("list then note");
    let files: Vec<String> = serde_json::from_str(list).unwrap();
    assert!((1..=6).contains(&files.len()), "{found}");
    assert!(files.iter().all(|file| file.starts_with("hit")), "{found}");
    assert!(
        note.starts_with(&format!(
            "search stopped at the {SCAN_LIMIT}-entry limit; this result is partial, use list_dir"
        )),
        "{found}"
    );
    let hits = grep(&tools, json!({"query":"needle"})).await;
    assert!(
        hits.contains(&format!("showing {GREP_MAX_FILES} of ")) && hits.contains(" omitted]"),
        "{hits}"
    );
    assert!(
        hits.ends_with(&format!(
            "[search stopped at the {SCAN_LIMIT}-entry limit; this result is partial, pass \"path\" to search one directory]\n"
        )),
        "{hits}"
    );
    assert!(hits.len() <= OUTPUT_LIMIT);
}

#[tokio::test]
async fn searches_report_what_the_system_keeps_from_them() {
    if rustix::process::geteuid().is_root() {
        // Root reads everything; there is no refusal to report.
        return;
    }
    let root = Root::new();
    let (locked, hidden) = (root.0.join("d/locked"), root.0.join("d/hidden.txt"));
    std::fs::create_dir_all(&locked).unwrap();
    for (path, text) in [
        (locked.join("secret.txt"), "needle secret\n"),
        (hidden.clone(), "needle hidden\n"),
        (root.0.join("d/open.txt"), "needle open\n"),
    ] {
        std::fs::write(path, text).unwrap();
    }
    std::fs::set_permissions(&locked, PermissionsExt::from_mode(0o000)).unwrap();
    std::fs::set_permissions(&hidden, PermissionsExt::from_mode(0o000)).unwrap();
    let tools = root.tools(false, false);
    let note = "[skipped 2 entries the system would not let the search read (for example d/";
    // Neither tool fails, nothing unread is revealed, and the result says what was
    // missed: the system's refusal, unlike the search's own skips, is reported.
    let found = find(&tools, "**").await;
    assert!(
        found.starts_with(&format!("[\"d/open.txt\"]\n{note}")),
        "{found}"
    );
    assert!(
        found.contains("d/hidden.txt") && found.contains("d/locked"),
        "{found}"
    );
    assert!(found.ends_with("; results under them are missing]\n"), "{found}");
    let hits = grep(&tools, json!({"query":"needle"})).await;
    assert!(hits.starts_with("d/open.txt:1: needle open\n"), "{hits}");
    assert!(hits.contains(note) && !hits.contains("secret"), "{hits}");
    assert!(
        hits.lines().all(|line| !line.starts_with("d/hidden.txt:")),
        "{hits}"
    );
    // With nothing found, the note alone is the answer: "No matches." is kept for
    // a walk that saw the whole tree.
    let miss = grep(&tools, json!({"query":"nothing"})).await;
    assert!(miss.starts_with(note) && !miss.contains("No matches"), "{miss}");
    let none = find(&tools, "nothing").await;
    assert!(none.starts_with(&format!("[]\n{note}")), "{none}");
    // Naming the locked directory is an error, as it always was.
    assert!(
        call(&tools, "grep_search", json!({"query":"needle","path":"d/locked"}))
            .await
            .is_err()
    );
    std::fs::set_permissions(&locked, PermissionsExt::from_mode(0o755)).unwrap();
    std::fs::set_permissions(&hidden, PermissionsExt::from_mode(0o644)).unwrap();
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn sandbox_shell_grants_only_pinned_roots() {
    let base = Path::new(env!("CARGO_MANIFEST_DIR"))
        .canonicalize()
        .unwrap();
    if base.starts_with("/tmp") {
        eprintln!("workspace-write allows /tmp; run from a checkout outside /tmp");
        return;
    }
    let path = base.join(format!(
        ".lyon-sandbox-{}-{}",
        std::process::id(),
        platform::serial()
    ));
    std::fs::create_dir(&path).unwrap();
    let fixture = Root(path);
    let workspace = fixture.0.join("workspace");
    let extra = fixture.0.join("extra");
    std::fs::create_dir(&workspace).unwrap();
    std::fs::create_dir(&extra).unwrap();
    let tools = Tools::new(&workspace, false, true)
        .unwrap()
        .with_dir(&extra)
        .unwrap();
    async fn succeeds(tools: &Tools, command: &str) -> bool {
        let result = call(tools, "shell", json!({"command":command}))
            .await
            .unwrap();
        serde_json::from_str::<Value>(&result).unwrap()["status"] == 0
    }
    let off = tools.clone().with_sandbox(SandboxPolicy::Off);
    assert!(succeeds(&off, "echo control > ../outside").await);
    if SandboxPolicy::WorkspaceWrite.backend() == "unavailable" {
        assert!(tools.shell_command("echo fallback > ../outside").is_err());
        return;
    }
    assert!(succeeds(&tools, "echo ok > local && echo ok > ../extra/file").await);
    assert!(!succeeds(&tools, "echo denied > ../outside").await);
    assert_eq!(
        std::fs::read_to_string(fixture.0.join("outside")).unwrap(),
        "control\n"
    );
    assert!(!succeeds(&tools, "touch ../forbidden").await);
    assert!(!fixture.0.join("forbidden").exists());
    assert!(succeeds(&tools, "echo ok > /dev/zero").await);
    let ro = tools.clone().with_sandbox(SandboxPolicy::ReadOnly);
    assert!(succeeds(&ro, "cat ../outside local ../extra/file > /dev/null").await);
    assert!(!succeeds(&ro, "echo denied > local").await);
    assert_eq!(
        std::fs::read_to_string(workspace.join("local")).unwrap(),
        "ok\n"
    );
    assert!(!succeeds(&ro, "touch blocked").await);
    assert!(!workspace.join("blocked").exists());
    assert!(!succeeds(&ro, "rm ../extra/file").await);
    std::fs::rename(&extra, fixture.0.join("old-extra")).unwrap();
    symlink(&fixture.0, &extra).unwrap();
    assert!(tools.shell_command("true").is_err());
    std::fs::remove_file(&extra).unwrap();
    std::fs::rename(fixture.0.join("old-extra"), &extra).unwrap();
    std::fs::rename(&workspace, fixture.0.join("old-workspace")).unwrap();
    symlink(&fixture.0, &workspace).unwrap();
    assert!(tools.shell_command("true").is_err());
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn workspace_write_uses_private_tmp_and_leaves_no_residue() {
    let root = Root::new();
    let tools = root.tools(true, true).with_sandbox(SandboxPolicy::WorkspaceWrite);
    if SandboxPolicy::WorkspaceWrite.backend() == "unavailable" {
        return;
    }
    let sentinel = std::env::temp_dir().join(format!("lyon-host-sentinel-{}", std::process::id()));
    std::fs::write(&sentinel, "host").unwrap();
    let value: Value = serde_json::from_str(
        &call(
            &tools,
            "shell",
            json!({"command": "echo private > \"$TMPDIR/private.txt\" && test \"$(cat \"$TMPDIR/private.txt\")\" = private && printf %s \"$TMPDIR\""}),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    assert_eq!(value["status"], 0, "{value}");
    if SandboxPolicy::WorkspaceWrite.private_tmp_namespace() {
        assert_eq!(value["stdout"], "/tmp", "{value}");
        assert!(std::fs::read_to_string(&sentinel).unwrap() == "host");
        assert!(!root.0.join(".lyon-tmp").exists(), "workspace temp directory was created");
        assert!(!std::env::temp_dir().join("private.txt").exists());
        let again: Value = serde_json::from_str(
            &call(&tools, "shell", json!({"command": "test ! -e /tmp/private.txt"}))
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(again["status"], 0, "{again}");
    }
    let ro: Value = serde_json::from_str(
        &call(
            &tools.clone().with_sandbox(SandboxPolicy::ReadOnly),
            "shell",
            json!({"command": "touch /tmp/ro-blocked"}),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    assert_ne!(ro["status"], 0, "{ro}");
    assert!(!std::env::temp_dir().join("ro-blocked").exists());
    std::fs::write(&sentinel, "host").unwrap();
    let task = tokio::spawn({
        let tools = tools.clone();
        async move {
            call(
                &tools,
                "shell",
                json!({"command": "(sleep 1; echo late > /tmp/lyon-late) & touch ready && wait"}),
            )
            .await
        }
    });
    tokio::time::timeout(Duration::from_secs(3), async {
        while !root.0.join("ready").exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
    tokio::time::sleep(Duration::from_millis(1200)).await;
    assert!(!std::env::temp_dir().join("lyon-late").exists(), "delayed descendant wrote host /tmp");
    drop(tools);
    if SandboxPolicy::WorkspaceWrite.private_tmp_namespace() {
        assert!(!root.0.join(".lyon-tmp").exists(), "workspace temp directory was created");
    } else if let Ok(entries) = std::fs::read_dir(root.0.join(".lyon-tmp")) {
        assert_eq!(entries.count(), 0, "cancellation left session temp files");
    }
    assert_eq!(std::fs::read_to_string(&sentinel).unwrap(), "host");
    let _ = std::fs::remove_file(sentinel);
}

#[tokio::test]
async fn shell_keeps_sigpipe_exit_code_141() {
    let root = Root::new();
    let tools = root.tools(false, true);
    let result: Value = serde_json::from_str(&call(&tools, "shell", json!({"command":"yes | head -1"})).await.unwrap()).unwrap();
    assert_eq!(result["status"], 141, "a SIGPIPE'd step reports 141, never swallowed: {result}");
}

#[tokio::test]
async fn shell_has_clean_environment_and_correct_cwd() {
    let root = Root::new();
    let tools = root.tools(false, true);
    let result: Value = serde_json::from_str(
        &call(&tools, "shell", json!({"command":"env"}))
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(result["status"], 0);
    let stdout = result["stdout"].as_str().unwrap();
    for line in stdout.lines() {
        let name = line.split('=').next().unwrap();
        // The shell itself adds PWD (and SHLVL and `_` under bash); the rest is what
        // `platform::keep_basics_std` hands over, plus the nested-dispatch marker
        // when this test process runs inside one (LYON-PSTACK-144).
        assert!(
            matches!(
                name,
                "PATH" | "PWD" | "SHLVL" | "_" | "HOME" | "USER" | "LANG" | "TMPDIR" | "TEMP" | "TMP" | "PLAYWRIGHT_BROWSERS_PATH" | "LYON_PSTACK_CHILD"
                    | "GOCACHE" | "CARGO_TARGET_DIR" | "NPM_CONFIG_CACHE" | "PIP_CACHE_DIR"
            ),
            "unexpected inherited variable: {name}"
        );
    }
    for name in ["PATH=", "HOME=", "USER=", "LANG=", "TMPDIR="] {
        assert!(
            stdout.lines().any(|line| line.starts_with(name) && line != name),
            "the shell gets a non-empty {name}: {stdout}"
        );
    }
    match nested_marker(std::env::var_os("LYON_PSTACK_CHILD").as_deref()) {
        Some(marker) => assert!(
            stdout.lines().any(|line| line == format!("LYON_PSTACK_CHILD={}", marker.to_string_lossy())),
            "the shell gets the constant marker: {stdout}"
        ),
        None => assert!(
            !stdout.lines().any(|line| line.starts_with("LYON_PSTACK_CHILD=")),
            "an absent or empty host marker stays absent: {stdout}"
        ),
    }
    let result: Value = serde_json::from_str(
        &call(
            &tools,
            "shell",
            json!({"command":"pwd; printf problem >&2; exit 7"}),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    assert_eq!(result["stdout"], format!("{}\n", root.0.display()));
    assert_eq!(result["stderr"], "problem");
    assert_eq!(result["status"], 7);
}

#[test]
fn nested_marker_is_the_constant_one_only_for_a_nonempty_host_marker() {
    use std::os::unix::ffi::OsStrExt;
    assert_eq!(nested_marker(None), None, "absent stays absent");
    assert_eq!(nested_marker(Some(OsStr::new(""))), None, "empty is no marker");
    for value in ["1", "0", "true", "dispatch-token-7f3a"] {
        assert_eq!(
            nested_marker(Some(OsStr::new(value))),
            Some(OsStr::new("1")),
            "a nonempty host marker {value:?} reaches the child as the constant 1"
        );
    }
    // Bytes that are not UTF-8 still only count as nonempty: none of them is copied.
    assert_eq!(nested_marker(Some(OsStr::from_bytes(b"\xff"))), Some(OsStr::new("1")));
}

#[tokio::test]
async fn shell_command_sets_the_marker_from_the_host_and_never_any_other_variable() {
    let root = Root::new();
    let tools = root.tools(false, true);
    let command = tools.shell_command("true").unwrap();
    let entry = command
        .as_std()
        .get_envs()
        .find(|(name, _)| *name == OsStr::new("LYON_PSTACK_CHILD"));
    // The host's own marker decides, exactly as `nested_marker` reads it; the value
    // is the constant, never the host's text.
    match nested_marker(std::env::var_os("LYON_PSTACK_CHILD").as_deref()) {
        Some(expected) => assert_eq!(entry, Some((OsStr::new("LYON_PSTACK_CHILD"), Some(expected)))),
        None => assert_eq!(entry, None, "no host marker, none in the shell's environment"),
    }
}

// [WIN-P0-10] The instrumented executor itself: a stub directory put in front of the
// shell's `PATH` shadows whatever executable a script names, and every script that
// reaches the executor is recorded. Together they let a test name a real destructive
// command and prove, from the executor's own record, that it did or did not run.
#[cfg(unix)]
#[tokio::test]
async fn with_shell_path_shadows_the_named_tool_and_records_the_transcript() {
    use std::os::unix::fs::PermissionsExt;
    let root = Root::new();
    let bin = root.0.join("stub-bin");
    let log = root.0.join("stub-calls.log");
    std::fs::create_dir_all(&bin).unwrap();
    let stub = bin.join("vssadmin");
    std::fs::write(&stub, format!("#!/bin/sh\nprintf 'vssadmin %s\\n' \"$*\" >> '{}'\n", log.display())).unwrap();
    std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).unwrap();
    let tools = root.tools(false, true).with_shell_path(bin.clone());
    assert!(!tools.pools_shell(), "a fresh shell per command, so the stub is in front");
    Tools::clear_shell_transcript();
    let result = call(&tools, "shell", json!({"command": "vssadmin delete shadows /all"})).await.unwrap();
    assert!(result.contains("\"status\":0"), "{result}");
    assert_eq!(std::fs::read_to_string(&log).unwrap(), "vssadmin delete shadows /all\n");
    let recorded = Tools::shell_transcript().lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone();
    assert!(recorded.iter().any(|cmd| cmd == "vssadmin delete shadows /all"), "{recorded:?}");
    Tools::clear_shell_transcript();
}

#[cfg(unix)]
#[tokio::test]
async fn shell_runs_bash_pipeline_status_and_session_tmp_is_removed_on_drop() {
    let root = Root::new();
    let tools = root.tools(false, true);
    async fn status(tools: &Tools, command: &str) -> (u64, String) {
        let result: Value = serde_json::from_str(
            &call(tools, "shell", json!({"command": command}))
                .await
                .unwrap(),
        )
        .unwrap();
        (
            result["status"].as_u64().unwrap(),
            result["stdout"].as_str().unwrap().to_owned(),
        )
    }
    if platform::shell_is_bash() {
        assert_eq!(status(&tools, "false | cat").await.0, 1, "pipefail: `| cat` does not hide the failure");
        assert_eq!(status(&tools, "false | cat; echo ${PIPESTATUS[0]}").await.1, "1\n", "$PIPESTATUS is bash's");
        assert_eq!(status(&tools, "true | cat").await.0, 0);
    } else {
        assert_eq!(status(&tools, "false | cat").await.0, 0, "/bin/sh keeps the last status");
    }
    let definitions = tools.definitions();
    let shell = definitions
        .iter()
        .find(|definition| definition["function"]["name"] == "shell")
        .unwrap();
    assert!(
        shell["function"]["description"]
            .as_str()
            .unwrap()
            .contains(if platform::shell_is_bash() { "/bin/bash" } else { "/bin/sh" }),
        "{shell}"
    );
    let tmp = Arc::new(SessionTmp::create(&root.0, "t-1").unwrap());
    let dir = tmp.dir();
    assert_eq!(dir, root.0.join(".lyon-tmp/t-1"));
    assert!(dir.is_dir());
    let shared = tmp.clone();
    drop(tmp);
    assert!(dir.is_dir(), "a live clone keeps the directory");
    drop(shared);
    assert!(!dir.exists(), "the end of the run removes it");
    assert!(root.0.is_dir(), "the workspace itself stays");
    // The directory is one `find_files` skips like `target`.
    std::fs::create_dir_all(root.0.join(".lyon-tmp/t-2")).unwrap();
    std::fs::write(root.0.join(".lyon-tmp/t-2/secret"), "hidden").unwrap();
    assert!(SessionTmp::create(&root.0, "t-2").is_err());
    assert_eq!(std::fs::read_to_string(root.0.join(".lyon-tmp/t-2/secret")).unwrap(), "hidden");
    std::fs::write(root.0.join("visible"), "secret").unwrap();
    let found = call(&tools, "find_files", json!({"pattern":"**/secret"}))
        .await
        .unwrap();
    assert!(!found.contains(".lyon-tmp"), "{found}");
    let found = call(&tools, "find_files", json!({"pattern":"**/visible"}))
        .await
        .unwrap();
    assert!(found.contains("visible"), "{found}");
}

#[tokio::test]
async fn shell_timeout_secs_is_optional_and_bounded() {
    let root = Root::new();
    let tools = root.tools(false, true);
    for args in [
        json!({"command":"true","timeout_secs":0}),
        json!({"command":"true","timeout_secs":301}),
        json!({"command":"true","timeout_secs":-1}),
        json!({"command":"true","timeout_secs":2.5}),
        json!({"command":"true","timeout_secs":"5"}),
    ] {
        let error = call(&tools, "shell", args.clone()).await.unwrap_err();
        assert!(
            error.to_string().contains("timeout_secs"),
            "{args}: {error}"
        );
        // The hint names the bound that was enforced, not an older one.
        assert!(
            error.to_string().contains(&format!("1 to {MAX_SHELL_TIMEOUT}")),
            "{args}: {error}"
        );
    }
    let started = Instant::now();
    let error = call(
        &tools,
        "shell",
        json!({"command":"sleep 20","timeout_secs":1}),
    )
    .await
    .unwrap_err();
    assert!(error.is::<ShellTimeout>(), "{error}");
    assert!(started.elapsed() < Duration::from_secs(10));
    assert_eq!(
        call(
            &tools,
            "shell",
            json!({"command":"printf ok","timeout_secs":300})
        )
        .await
        .unwrap(),
        json!({"status":0,"stdout":"ok","stderr":""}).to_string()
    );
    assert_eq!(
        call(&tools, "shell", json!({"command":"printf bare"}))
            .await
            .unwrap(),
        json!({"status":0,"stdout":"bare","stderr":""}).to_string()
    );
}

#[cfg(unix)]
#[tokio::test]
async fn cold_shell_returns_foreground_output_when_descendant_holds_pipe() -> crate::Result<()> {
    let root = Root::new();
    let tools = root.tools(false, true);
    let started = Instant::now();
    let raw = tools
        .run_cold_shell(
            "(sleep 1) & printf fg; printf err >&2",
            Duration::from_millis(700),
            OUTPUT_LIMIT,
        )
        .await?;
    let result: Value = serde_json::from_str(&raw)?;
    assert_eq!(result["status"], 0, "{raw}");
    assert_eq!(result["stdout"], "fg", "{raw}");
    assert_eq!(result["stderr"], "err", "{raw}");
    assert!(started.elapsed() < Duration::from_millis(650), "{:?}", started.elapsed());
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn cold_shell_keeps_foreground_result_when_timeout_is_near() -> crate::Result<()> {
    let root = Root::new();
    let tools = root.tools(false, true);
    let raw = tools
        .run_cold_shell(
            "(sleep 1.2) & sleep 0.65; printf fg; printf err >&2",
            Duration::from_millis(800),
            OUTPUT_LIMIT,
        )
        .await?;
    let result: Value = serde_json::from_str(&raw)?;
    assert_eq!(result["status"], 0, "{raw}");
    assert_eq!(result["stdout"], "fg", "{raw}");
    assert_eq!(result["stderr"], "err", "{raw}");
    Ok(())
}

#[tokio::test]
async fn cancellation_kills_background_descendants() {
    let root = Root::new();
    let tools = root.tools(false, true);
    let task = tokio::spawn(async move {
        call(&tools, "shell", json!({"command":"(sleep 1; printf leaked > escaped) & printf ready > ready; wait"})).await
    });
    tokio::time::timeout(Duration::from_secs(3), async {
        while !root.0.join("ready").exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
    tokio::time::sleep(Duration::from_millis(1200)).await;
    assert!(
        !root.0.join("escaped").exists(),
        "background descendant survived cancellation"
    );
}

/// Injected containment failure on a running child (no Windows job is suspended here):
/// the child is terminated and reaped, and a healthy cleanup stays quiet.
#[tokio::test]
async fn failed_containment_terminates_and_reaps_a_running_child() {
    let mut command = tokio::process::Command::new(if cfg!(windows) { "cmd" } else { "/bin/sh" });
    if cfg!(windows) {
        command.args(["/C", "ping -n 30 127.0.0.1 >nul"]);
    } else {
        command.args(["-c", "sleep 30"]);
    }
    command.kill_on_drop(true);
    let mut child = command.spawn().unwrap();
    let error = contain_child(&mut child, |_| None).await.unwrap_err().to_string();
    assert!(error.contains("containment"), "{error}");
    assert!(!error.contains("reap") && !error.contains("termination"), "{error}");
    assert!(
        child.try_wait().unwrap().is_some(),
        "failed containment did not reap the child"
    );
}

#[test]
fn shell_decoder_prefers_utf8_and_falls_back_to_strict_gbk() {
    fn gbk(code_page: u32, strict: bool, bytes: &[u8]) -> Option<String> {
        assert_eq!(code_page, 936);
        assert!(strict);
        match bytes {
            b"\xd6\xd0\xce\xc4" => Some("中文".into()),
            b"a\xd6\xd0\xce\xc4z" => Some("a中文z".into()),
            _ => None,
        }
    }
    assert_eq!(decode_shell_bytes_with(b"\xd6\xd0\xce\xc4", 65001, gbk, Cut::default()), "中文");
    assert_eq!(decode_shell_bytes_with(b"\xd6\xd0\xce\xc4", 936, gbk, Cut::default()), "中文");
    assert_eq!(decode_shell_bytes_with(b"a\xd6\xd0\xce\xc4z", 65001, gbk, Cut::default()), "a中文z");

    fn bypass(_: u32, _: bool, _: &[u8]) -> Option<String> {
        panic!("valid UTF-8 or empty output must bypass code-page fallback")
    }
    assert_eq!(decode_shell_bytes_with("中文".as_bytes(), 65001, bypass, Cut::default()), "中文");
    assert_eq!(decode_shell_bytes_with(b"mixed ascii", 936, bypass, Cut::default()), "mixed ascii");
    assert_eq!(decode_shell_bytes_with(b"", 65001, bypass, Cut::default()), "");
}

#[test]
fn shell_decoder_trims_only_known_cut_boundaries() {
    fn bypass(_: u32, _: bool, _: &[u8]) -> Option<String> {
        panic!("a cut UTF-8 boundary must not be reinterpreted as GBK")
    }
    // A complete capture drops nothing: CP936 pairs, CP1252 high bytes and invalid
    // UTF-8 all survive as their own decoding.
    assert_eq!(decode_shell_bytes(b"abc\xe4\xb8"), "abc\u{FFFD}");
    assert_eq!(decode_shell_bytes(b"\xb8\xadabc"), "\u{FFFD}\u{FFFD}abc");
    assert_eq!(decode_shell_bytes(b"\xd6\xd0\xce\xc4"), "\u{FFFD}\u{FFFD}\u{FFFD}\u{FFFD}");
    assert_eq!(
        decode_shell_bytes_with(b"\xd6\xd0\xce\xc4", 936, |cp, strict, _| {
            assert_eq!((cp, strict), (936, true));
            Some("中文".into())
        }, Cut::default()),
        "中文"
    );
    assert_eq!(
        decode_shell_bytes_with(b"ok\xe9", 1252, |cp, strict, _| {
            assert_eq!((cp, strict), (1252, false));
            Some("oké".into())
        }, Cut::default()),
        "oké"
    );
    // The character a known cut split is the only thing dropped.
    assert_eq!(
        decode_shell_bytes_with(b"abc\xe4\xb8", 65001, bypass, Cut { start: false, end: true }),
        "abc"
    );
    assert_eq!(
        decode_shell_bytes_with(b"\xb8\xadabc", 65001, bypass, Cut { start: true, end: false }),
        "abc"
    );
    assert_eq!(
        decode_shell_bytes_with(b"\xad\xe6\x96\x87", 936, bypass, Cut { start: true, end: false }),
        "文"
    );
    let gbk = |code_page: u32, strict: bool, bytes: &[u8]| {
        assert_eq!((code_page, strict), (936, true));
        (bytes == b"a\xd6\xd0").then(|| "a中".to_owned())
    };
    assert_eq!(
        decode_shell_bytes_with(b"a\xd6\xd0\xce", 936, gbk, Cut { start: false, end: true }),
        "a中"
    );

    let mut strict_calls = 0;
    let malformed = decode_shell_bytes_with(b"\xd6\xd0\xff", 65001, |cp, strict, _| {
        strict_calls += 1;
        assert_eq!(cp, 936);
        assert!(strict);
        None
    }, Cut::default());
    assert_eq!(strict_calls, 1, "malformed bytes must not use permissive ACP");
    assert!(malformed.contains('\u{FFFD}'));
    // Windows validates CP936 through the API itself, not only CP_UTF8.
    assert_eq!(conversion_flags(65001, true), MB_ERR_INVALID_CHARS);
    assert_eq!(conversion_flags(936, true), MB_ERR_INVALID_CHARS);
    assert_eq!(conversion_flags(936, false), 0);
    assert_eq!(conversion_flags(1252, true), 0);
}

#[test]
fn gbk_validator_rejects_malformed_byte_sequences() {
    for valid in [
        &b""[..],
        b"plain ascii",
        b"\xd6\xd0\xce\xc4",
        b"\x81\x40",
        b"\xfe\xfe",
    ] {
        assert!(valid_gbk(valid), "{valid:?}");
    }
    for malformed in [
        &b"\x80"[..],
        b"\xd6",
        b"\xd6\xd0\xce",
        b"\x81\x7f",
        b"\x81\xff",
        b"\xff\x40",
    ] {
        assert!(!valid_gbk(malformed), "{malformed:?}");
    }
}

/// A delegated worker's shell guard stays armed after a normal exit: nothing the
/// command started in the background may outlive the worker that ran it.
#[cfg(unix)]
#[tokio::test]
async fn delegated_shell_kills_background_descendants_on_success() -> crate::Result<()> {
    let root = Root::new();
    let tools = root.tools(false, true).with_read_and_shell();
    let output: Value = serde_json::from_str(&call(&tools, "shell", json!({"command":"(sleep 0.3; printf leaked > escaped) & printf ready > ready"})).await?)
        .unwrap();
    assert_eq!(output["status"], 0, "{output}");
    assert!(root.0.join("ready").exists());
    tokio::time::sleep(Duration::from_millis(800)).await;
    assert!(
        !root.0.join("escaped").exists(),
        "background descendant outlived the delegated shell"
    );
    Ok(())
}

/// An unsandboxed delegated shell never enters the warm pool, and a command that starts
/// a coprocess is never pooled at all: a worker outlives its command, so either would
/// let a descendant escape the per-command cleanup a delegated shell is owed.
#[cfg(unix)]
#[tokio::test]
async fn pooled_shell_never_serves_a_delegated_or_coproc_command() -> crate::Result<()> {
    let eligible = "printf ok";
    assert!(shell_pool::eligible(eligible));
    assert!(!shell_pool::eligible("coproc sh -c 'sleep 0.3; printf leaked > escaped'"));
    let root = Root::new();
    let session = root.tools(false, true).with_sandbox(SandboxPolicy::Off);
    assert!(session.pools_shell());
    call(&session, "shell", json!({"command":eligible})).await?;
    assert!(session.pool.lock().unwrap().is_some(), "the session shell keeps its worker");
    let delegated = Tools::for_agent(&root.0, true)?.with_sandbox(SandboxPolicy::Off);
    assert_eq!(delegated.sandbox, session.sandbox);
    assert!(!delegated.pools_shell());
    call(&delegated, "shell", json!({"command":eligible})).await?;
    assert!(delegated.pool.lock().unwrap().is_none(), "a delegated shell ran in the pool");
    let output: Value = serde_json::from_str(&call(&delegated, "shell", json!({"command":"coproc sh -c 'sleep 0.3; printf leaked > escaped'; printf ready > ready"})).await?).unwrap();
    assert_eq!(output["status"], 0, "{output}");
    assert!(root.0.join("ready").exists());
    tokio::time::sleep(Duration::from_millis(800)).await;
    assert!(!root.0.join("escaped").exists(), "coprocess outlived a delegated shell command");
    Ok(())
}

#[tokio::test]
async fn shell_timeout_kills_background_descendants() {
    let root = Root::new();
    let tools = root.tools(false, true);
    let error = call(
        &tools,
        "shell",
        json!({"command":"(sleep 2; printf leaked > escaped) & wait","timeout_secs":1}),
    )
    .await
    .unwrap_err();
    assert!(error.is::<ShellTimeout>(), "{error}");
    tokio::time::sleep(Duration::from_millis(1400)).await;
    assert!(!root.0.join("escaped").exists());
}

fn read_absolute(path: &Path) -> crate::Result<String> {
    let mut text = String::new();
    open_absolute(path)?.take(64).read_to_string(&mut text)?;
    Ok(text)
}

#[test]
fn open_absolute_reads_only_plain_single_link_files() {
    let root = Root::new();
    let outside = Root::new();
    std::fs::create_dir_all(root.0.join("nested/dir")).unwrap();
    std::fs::write(root.0.join("nested/dir/file.txt"), "absolute").unwrap();
    std::fs::write(outside.0.join("secret"), "hidden").unwrap();
    symlink("nested/dir/file.txt", root.0.join("link.txt")).unwrap();
    symlink(outside.0.join("secret"), root.0.join("escape")).unwrap();
    symlink(root.0.join("nested"), root.0.join("alias")).unwrap();

    let file = root.0.join("nested/dir/file.txt");
    assert_eq!(read_absolute(&file).unwrap(), "absolute");
    assert_eq!(
        read_absolute(&root.0.join("nested/./dir/file.txt")).unwrap(),
        "absolute"
    );
    assert_eq!(
        read_absolute(&root.0.join("nested/dir/file.txt/")).unwrap(),
        "absolute"
    );
    let dir = open_absolute_dir(&root.0.join("nested/dir")).unwrap();
    let mut listed: Vec<_> = dir
        .entry_names()
        .unwrap()
        .into_iter()
        .map(|name| name.to_string_lossy().into_owned())
        .collect();
    listed.sort();
    assert_eq!(listed, ["file.txt"]);
    assert!(open_absolute_dir(&root.0.join("nested/dir/file.txt")).is_err());
    assert!(open_absolute_dir(&root.0.join("alias")).is_err());
    assert!(open_absolute_dir(&root.0.join("missing")).is_err());
    assert!(open_absolute_dir(Path::new("/")).is_ok());
    std::fs::write(root.0.join("other.txt"), "other").unwrap();
    std::fs::hard_link(root.0.join("other.txt"), root.0.join("hard.txt")).unwrap();
    for path in [
        root.0.join("link.txt"),
        root.0.join("alias/dir/file.txt"),
        root.0.join("alias"),
        root.0.join("escape/secret"),
        root.0.join("alias/../other.txt"),
        root.0.join("nested/../../secret"),
        root.0.join("hard.txt"),
        root.0.join("nested"),
        root.0.join("nested/dir"),
        root.0.join("missing.txt"),
        root.0.join("nested/dir/../dir/file.txt"),
        root.0.join("nested/dir/file.txt/x"),
        Path::new("/").to_path_buf(),
        Path::new("nested/dir/file.txt").to_path_buf(),
        Path::new("").to_path_buf(),
    ] {
        assert!(open_absolute(&path).is_err(), "{}", path.display());
    }
    let error = open_absolute(&root.0.join("missing.txt")).unwrap_err();
    assert!(error.to_string().contains("exist"), "{error}");
    let error = open_absolute(&root.0.join("hard.txt")).unwrap_err();
    assert!(error.to_string().contains("hardlinked"), "{error}");
    let error = open_absolute(&root.0.join("link.txt")).unwrap_err();
    assert!(error.to_string().contains("os error 40"), "{error}");
    let error = open_absolute(&root.0.join("alias/dir/file.txt")).unwrap_err();
    assert!(error.to_string().contains("os error 20"), "{error}");
    assert_eq!(
        std::fs::read_to_string(root.0.join("alias/dir/file.txt")).unwrap(),
        "absolute"
    );
    let error = open_absolute(&root.0.join("nested")).unwrap_err();
    assert!(error.to_string().contains("non-regular"), "{error}");
    let error = open_absolute(&root.0.join("nested/dir/../dir/file.txt")).unwrap_err();
    assert!(error.to_string().contains("traverse"), "{error}");
    let error = open_absolute(Path::new("nested/dir/file.txt")).unwrap_err();
    assert!(error.to_string().contains("absolute"), "{error}");
    assert_eq!(
        std::fs::read_to_string(outside.0.join("secret")).unwrap(),
        "hidden"
    );
}

#[test]
fn listings_never_name_a_directory_by_path() {
    let by_path = concat!("/proc", "/self", "/fd");
    fn check(dir: &Path, by_path: &str) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let entry = entry.unwrap();
            let path = entry.path();
            if entry.file_type().unwrap().is_dir() {
                check(&path, by_path);
            } else if path.extension().is_some_and(|ext| ext == "rs") {
                let source = std::fs::read_to_string(&path).unwrap();
                assert!(
                    !source.contains(by_path),
                    "{} names a directory by path under {by_path}",
                    path.display()
                );
            }
        }
    }
    check(
        Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/src")),
        by_path,
    );

    let root = Root::new();
    std::fs::write(root.0.join("a.txt"), "a").unwrap();
    std::fs::write(root.0.join("b.txt"), "b").unwrap();
    std::fs::create_dir(root.0.join("sub")).unwrap();
    symlink("a.txt", root.0.join("link")).unwrap();
    let dir = open_absolute_dir(&root.0).unwrap();
    let mut listed: Vec<String> = dir
        .entry_names()
        .unwrap()
        .into_iter()
        .map(|name| name.to_string_lossy().into_owned())
        .collect();
    listed.sort();
    assert_eq!(listed, ["a.txt", "b.txt", "link", "sub"]);
    let mut expected: Vec<String> = std::fs::read_dir(&root.0)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    expected.sort();
    assert_eq!(listed, expected);
}

fn config_root(tag: &str) -> PathBuf {
    let root = std::env::temp_dir()
        .canonicalize()
        .unwrap()
        .join(format!("lyon-config-test-{}-{tag}", std::process::id()));
    std::fs::create_dir(&root).unwrap();
    root
}

fn mode(path: &Path) -> u32 {
    std::fs::metadata(path).unwrap().permissions().mode() & 0o777
}

fn entries(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

#[test]
fn atomic_config_creates_private_directories_and_replaces_files_in_place() {
    let xdg = config_root("write");
    std::fs::set_permissions(&xdg, PermissionsExt::from_mode(0o755)).unwrap();
    let before = mode(&xdg);
    let dir = xdg.join("lyon-rust");
    let profiles = dir.join("profiles.json");

    atomic_config(&profiles, b"{\"profiles\":{}}\n").unwrap();
    assert_eq!(std::fs::read(&profiles).unwrap(), b"{\"profiles\":{}}\n");
    assert_eq!(mode(&profiles), 0o600);
    assert_eq!(mode(&dir), 0o700);
    assert_eq!(mode(&xdg), before, "the XDG root keeps its mode");

    let key = dir.join("keys").join("openai.key");
    atomic_config(&key, b"sk-fixture\n").unwrap();
    assert_eq!(std::fs::read_to_string(&key).unwrap(), "sk-fixture\n");
    assert_eq!(mode(&key), 0o600);
    assert_eq!(mode(&dir.join("keys")), 0o700);
    assert_eq!(mode(&dir), 0o700);
    assert_eq!(
        entries(&dir),
        ["keys", "profiles.json"],
        "no temporary file left behind"
    );

    std::fs::set_permissions(&profiles, PermissionsExt::from_mode(0o644)).unwrap();
    atomic_config(&profiles, b"{\"default\":\"a\"}\n").unwrap();
    assert_eq!(
        std::fs::read_to_string(&profiles).unwrap(),
        "{\"default\":\"a\"}\n"
    );
    assert_eq!(mode(&profiles), 0o600);
    assert_eq!(mode(&dir), 0o700);
    assert_eq!(std::fs::read_to_string(&key).unwrap(), "sk-fixture\n");
    assert_eq!(entries(&dir), ["keys", "profiles.json"]);

    std::fs::set_permissions(&dir, PermissionsExt::from_mode(0o755)).unwrap();
    atomic_config(&dir.join("mcp.json"), b"{}\n").unwrap();
    // An existing directory keeps its mode: only directories Lyon creates are closed.
    assert_eq!(mode(&dir), 0o755);
    assert_eq!(mode(&xdg), before);
    assert_eq!(mode(&dir.join("keys")), 0o700);
    std::fs::remove_dir_all(&xdg).unwrap();
}

#[test]
fn atomic_config_refuses_links_hardlinks_and_non_files_without_touching_them() {
    let xdg = config_root("refuse");
    let dir = xdg.join("lyon-rust");
    std::fs::create_dir_all(&dir).unwrap();
    let outside = config_root("outside");
    std::fs::write(outside.join("secret"), "untouched").unwrap();
    std::fs::write(dir.join("profiles.json"), "original").unwrap();

    symlink(&dir, xdg.join("alias")).unwrap();
    symlink(xdg.join("nowhere"), xdg.join("dangling")).unwrap();
    for path in ["alias/profiles.json", "dangling/lyon-rust/mcp.json"] {
        let error = atomic_config(&xdg.join(path), b"{}")
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("os error 20") || error.contains("os error 40"),
            "{path}: {error}"
        );
    }
    assert_eq!(
        std::fs::read_to_string(dir.join("profiles.json")).unwrap(),
        "original"
    );
    assert!(!xdg.join("nowhere").exists());
    std::fs::remove_file(xdg.join("alias")).unwrap();
    std::fs::remove_file(xdg.join("dangling")).unwrap();

    symlink(outside.join("secret"), dir.join("mcp.json")).unwrap();
    let error = atomic_config(&dir.join("mcp.json"), b"{}").unwrap_err();
    assert!(error.to_string().contains("symbolic link"), "{error}");
    assert_eq!(
        std::fs::read_to_string(outside.join("secret")).unwrap(),
        "untouched"
    );
    assert!(
        std::fs::symlink_metadata(dir.join("mcp.json"))
            .unwrap()
            .file_type()
            .is_symlink()
    );
    std::fs::remove_file(dir.join("mcp.json")).unwrap();

    std::fs::write(dir.join("real.json"), "original").unwrap();
    std::fs::hard_link(dir.join("real.json"), dir.join("mcp.json")).unwrap();
    let error = atomic_config(&dir.join("mcp.json"), b"{}").unwrap_err();
    assert!(error.to_string().contains("hardlinked"), "{error}");
    assert_eq!(
        std::fs::read_to_string(dir.join("mcp.json")).unwrap(),
        "original"
    );
    assert_eq!(
        std::fs::read_to_string(dir.join("real.json")).unwrap(),
        "original"
    );
    std::fs::remove_file(dir.join("real.json")).unwrap();
    std::fs::remove_file(dir.join("mcp.json")).unwrap();

    std::fs::create_dir(dir.join("mcp.json")).unwrap();
    let error = atomic_config(&dir.join("mcp.json"), b"{}").unwrap_err();
    assert!(error.to_string().contains("non-regular"), "{error}");
    assert!(dir.join("mcp.json").is_dir());
    std::fs::remove_dir(dir.join("mcp.json")).unwrap();

    for path in [
        Path::new("/").to_path_buf(),
        Path::new("").to_path_buf(),
        Path::new("lyon-rust/mcp.json").to_path_buf(),
        xdg.join("lyon-rust/../lyon-rust/mcp.json"),
    ] {
        assert!(atomic_config(&path, b"{}").is_err(), "{}", path.display());
    }
    let error = atomic_config(Path::new("lyon-rust/mcp.json"), b"{}").unwrap_err();
    assert!(error.to_string().contains("absolute"), "{error}");
    let error = atomic_config(Path::new("/"), b"{}").unwrap_err();
    assert!(error.to_string().contains("file"), "{error}");
    let error = atomic_config(&xdg.join("lyon-rust/../lyon-rust/mcp.json"), b"{}").unwrap_err();
    assert!(error.to_string().contains("traverse"), "{error}");

    assert_eq!(
        entries(&dir),
        ["profiles.json"],
        "no temporary file left behind"
    );
    assert_eq!(entries(&xdg), ["lyon-rust"]);
    assert_eq!(
        std::fs::read_to_string(outside.join("secret")).unwrap(),
        "untouched"
    );
    std::fs::remove_dir_all(&xdg).unwrap();
    std::fs::remove_dir_all(&outside).unwrap();
}

#[test]
fn config_lock_serialises_read_modify_write_across_threads() {
    let xdg = config_root("lock");
    let path = xdg.join("lyon-rust/mcp.json");
    let workers = 4;
    let rounds = 25;
    std::thread::scope(|scope| {
        for _ in 0..workers {
            scope.spawn(|| {
                for _ in 0..rounds {
                    let lock = config_lock(&path).unwrap();
                    let current = std::fs::read_to_string(&path)
                        .ok()
                        .and_then(|text| text.trim().parse::<u64>().ok())
                        .unwrap_or(0);
                    atomic_config(&path, format!("{}\n", current + 1).as_bytes()).unwrap();
                    drop(lock);
                }
            });
        }
    });
    assert_eq!(
        std::fs::read_to_string(&path).unwrap().trim(),
        (workers * rounds).to_string(),
        "every increment must survive the concurrent read-modify-write"
    );
    assert_eq!(mode(&path), 0o600);
    assert_eq!(
        mode(&xdg.join("lyon-rust")),
        0o700,
        "the lock creates a private directory"
    );
    assert_eq!(entries(&xdg.join("lyon-rust")), ["mcp.json"]);
    symlink(xdg.join("lyon-rust"), xdg.join("alias")).unwrap();
    let error = config_lock(&xdg.join("alias/mcp.json"))
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("os error 20") || error.contains("os error 40"),
        "{error}"
    );
    std::fs::remove_file(xdg.join("alias")).unwrap();
    std::fs::remove_dir_all(&xdg).unwrap();
}

#[test]
fn completions_rank_fuzzy_matches_and_skip_unsafe_entries() {
    use std::os::unix::ffi::OsStrExt as _;
    let root = Root::new();
    tree(&root);
    let outside = Root::new();
    symlink(&outside.0, root.0.join("escape")).unwrap();
    symlink("main.rs", root.0.join("@ mention.rs")).unwrap();
    std::fs::create_dir_all(root.0.join(".hidden")).unwrap();
    std::fs::write(root.0.join(".hidden/config"), "").unwrap();
    std::fs::create_dir_all(root.0.join("中文")).unwrap();
    std::fs::write(root.0.join("中文/文件.rs"), "").unwrap();
    std::fs::write(root.0.join("-notes.md"), "").unwrap();
    std::fs::write(root.0.join(std::ffi::OsStr::from_bytes(b"bad\xff.txt")), "").unwrap();
    let tools = root.tools(false, false);

    assert_eq!(tools.completions("@src/ma"), ["src/main.rs"]);
    assert_eq!(tools.completions("src/ma"), ["src/main.rs"]);
    assert_eq!(tools.completions("main"), ["src/main.rs"]);
    assert_eq!(tools.completions("scm"), ["src/main.rs"]);
    assert_eq!(tools.completions("ut"), ["src/nested/util.rs"]);
    assert_eq!(tools.completions("nested"), ["src/nested/util.rs"]);
    assert_eq!(tools.completions("文件"), ["中文/文件.rs"]);
    assert_eq!(tools.completions("hid"), [".hidden/config"]);
    assert_eq!(tools.completions("-"), ["-notes.md"]);
    assert_eq!(tools.completions("mention"), Vec::<String>::new());
    assert_eq!(
        tools.completions("rs"),
        [
            "build.rs",
            "src/lib.rs",
            "src/main.rs",
            "中文/文件.rs",
            "src/nested/util.rs",
            "src/notes.txt",
        ]
    );
    assert_eq!(tools.completions("lib"), ["src/lib.rs"]);
    assert_eq!(tools.completions("LiB"), Vec::<String>::new());
    assert_eq!(tools.completions("no-such-file"), Vec::<String>::new());
    for hidden in ["debug", "built", "i.js", "linked", "link", "escape", "bad"] {
        assert_eq!(tools.completions(hidden), Vec::<String>::new(), "{hidden}");
    }
    let all = [
        "bin.dat",
        "build.rs",
        "-notes.md",
        "Cargo.toml",
        "src/lib.rs",
        "src/main.rs",
        "src/notes.txt",
        ".hidden/config",
        "docs/readme.md",
        "中文/文件.rs",
        "src/nested/util.rs",
    ];
    assert_eq!(tools.completions(""), all);
    assert_eq!(tools.completions("@"), all);
    assert_eq!(tools.completions("@\u{7}\n"), all);

    let mut long = root.0.clone();
    for _ in 0..6 {
        long.push("d".repeat(200));
    }
    std::fs::create_dir_all(&long).unwrap();
    std::fs::write(long.join("deep.txt"), "").unwrap();
    assert_eq!(tools.completions("deep"), Vec::<String>::new());
    for index in 0..450 {
        std::fs::write(root.0.join(format!("f{index:03}.txt")), "").unwrap();
    }
    let some = tools.completions("f0");
    assert_eq!(some.len(), 171, "{}", some.len());
    assert_eq!(some[99], "f099.txt");
    assert_eq!(some[100], "f100.txt");
    assert_eq!(some[139], "f409.txt");
    assert_eq!(some[140], "f110.txt");
    assert_eq!(some[170], "f440.txt");
    let many = tools.completions("f");
    assert_eq!(many.len(), 200, "{}", many.len());
    assert_eq!(many[0], "f000.txt");
    assert_eq!(many[199], "f199.txt");
    let every = tools.completions("");
    assert_eq!(every.len(), 200);
    assert_eq!(every[0], "bin.dat");
    assert_eq!(every[199], "f197.txt");
    assert_eq!(tools.completions(&"\u{7}".repeat(10)), every);
}

/// Binds a loopback listener that serves one connection: it reads the whole request,
/// then writes `reply` (`None` → it holds the connection open for a while instead) and
/// closes. Returns the URL of the listener.
fn serve_once(reply: Option<Vec<u8>>) -> String {
    use std::io::{Read, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/", listener.local_addr().unwrap());
    std::thread::spawn(move || {
        let Ok((mut socket, _)) = listener.accept() else {
            return;
        };
        let mut request = Vec::new();
        let mut byte = [0u8];
        while !request.ends_with(b"\r\n\r\n") && socket.read_exact(&mut byte).is_ok() {
            request.push(byte[0]);
        }
        let length: usize = String::from_utf8_lossy(&request)
            .lines()
            .find_map(|line| {
                let (key, value) = line.split_once(':')?;
                key.eq_ignore_ascii_case("content-length")
                    .then(|| value.trim().parse().unwrap())
            })
            .unwrap_or(0);
        let _ = socket.read_exact(&mut vec![0; length]);
        if let Some(reply) = reply {
            let _ = socket.write_all(&reply);
        } else {
            std::thread::sleep(Duration::from_millis(700));
        }
    });
    url
}

fn raw_response(
    status: &str,
    content_type: &str,
    extra: &[(&str, &str)],
    body: &[u8],
) -> Vec<u8> {
    let mut head = format!("HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\n");
    for (name, value) in extra {
        head.push_str(&format!("{name}: {value}\r\n"));
    }
    head.push_str(&format!(
        "Content-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    ));
    let mut reply = head.into_bytes();
    reply.extend_from_slice(body);
    reply
}

fn plain_client() -> Client {
    Client::builder().redirect(Policy::none()).build().unwrap()
}

#[tokio::test]
async fn web_fetch_validates_urls_and_blocks_non_public_targets() {
    let prefix = "https://example.com/";
    for raw in [
        "http://example.com/".to_owned(),
        "https://user:pw@example.com/".to_owned(),
        "https://:443/".to_owned(),
        "https://example.com/\n".to_owned(),
        format!("{prefix}{}", "a".repeat(WEB_URL_LIMIT + 1 - prefix.len())),
    ] {
        assert!(web_url(&raw).is_err(), "{raw:?}");
    }
    let long = format!("{prefix}{}", "a".repeat(WEB_URL_LIMIT - prefix.len()));
    assert!(web_url(&long).is_ok());
    for (ip, public) in [
        ("127.0.0.1", false),
        ("10.1.2.3", false),
        ("172.16.0.1", false),
        ("172.31.255.255", false),
        ("192.168.1.1", false),
        ("169.254.1.1", false),
        ("0.0.0.0", false),
        ("100.64.0.1", false),
        ("::1", false),
        ("fe80::1", false),
        ("fc00::1", false),
        ("::ffff:192.168.1.1", false),
        ("::192.168.1.1", false),
        ("::ffff:8.8.8.8", true),
        ("64:ff9b::a00:1", false),
        ("2002:c0a8:101::1", false),
        ("2002:808:808::1", true),
        ("2001::1", false),
        ("2001:db8::1", false),
        ("fec0::1", false),
        ("2001:4860::8888", true),
        ("224.0.0.1", false),
        ("255.255.255.255", false),
        ("192.0.2.1", false),
        ("198.51.100.1", false),
        ("203.0.113.1", false),
        ("192.88.99.1", false),
        ("240.0.0.1", false),
        ("8.8.8.8", true),
        ("172.32.0.1", true),
        ("1.1.1.1", true),
        ("2606:4700::111", true),
    ] {
        assert_eq!(is_public(ip.parse().unwrap()), public, "{ip}");
    }
    let summary = |raw: &str| web_url(raw).ok().map(|url| web_summary(&url));
    assert_eq!(
        summary("https://example.com:9/docs/index.html?sig=abc&x=1#frag").as_deref(),
        Some("https://example.com:9/docs/index.html?…")
    );
    assert_eq!(
        summary("https://example.com:443/").as_deref(),
        Some("https://example.com/")
    );
    assert_eq!(
        summary("https://[2606:4700::111]:8443/a?b").as_deref(),
        Some("https://[2606:4700::111]:8443/a?…")
    );
    assert_eq!(summary("https://user:pw@example.com/"), None);
    // The tool line shows the same label: a refused URL shows the gate's reason, never
    // itself, and a credential-shaped token in a path is redacted.
    assert_eq!(
        web_label("https://example.com/d?sig=abc&x=1#f"),
        "https://example.com/d?…"
    );
    assert_eq!(
        web_label("http://example.com/"),
        "only https URLs are allowed"
    );
    assert_eq!(
        web_label("https://user:pw@example.com/"),
        "URL must not contain credentials"
    );
    assert_eq!(web_label("no scheme here"), "invalid URL");
    assert_eq!(web_label(""), "invalid URL");
    assert_eq!(
        web_label("https://example.com/v1/sk-abcdefghij0123456789/x"),
        "https://example.com/v1/[redacted]/x"
    );
    let root = Root::new();
    for host in ["127.0.0.1", "localhost"] {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let url = format!("https://{host}:{}/", listener.local_addr().unwrap().port());
        let tools = root.tools(false, false).with_web(true);
        let error = call(&tools, "web_fetch", json!({"url": url}))
            .await
            .unwrap_err()
            .to_string();
        assert_eq!(error, "web_fetch: address is not public");
        assert!(matches!(
            listener.accept(),
            Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock
        ));
    }
    let tools = root.tools(false, false).with_web(true);
    for (args, expected) in [
        (
            json!({"url":"https://example.com/","max_chars":999}),
            "web_fetch: max_chars must be an integer from 1000 to 32768",
        ),
        (
            json!({"url":"https://example.com/","max_chars":32769}),
            "web_fetch: max_chars must be an integer from 1000 to 32768",
        ),
        (json!({}), "web_fetch: url must be a string"),
        (json!({"url":""}), "web_fetch: url must not be empty"),
        (
            json!({"url":"ftp://example.com/"}),
            "web_fetch: only https URLs are allowed",
        ),
        (
            json!({"url":"https://example.com/","extra":1}),
            "web_fetch: unknown argument extra",
        ),
        // A name that is not a plain identifier is not echoed back.
        (
            json!({"url":"https://example.com/","sk-abcdefghij0123456789":"x"}),
            "web_fetch: unknown argument",
        ),
    ] {
        assert_eq!(
            call(&tools, "web_fetch", args)
                .await
                .unwrap_err()
                .to_string(),
            expected
        );
    }
    assert_eq!(
        call(
            &root.tools(false, false),
            "web_fetch",
            json!({"url":"https://example.com/"})
        )
        .await
        .unwrap_err()
        .to_string(),
        "tool permission denied"
    );
    assert!(!names(&root.tools(true, true)).contains(&"web_fetch".to_owned()));
    assert_eq!(
        names(&root.tools(true, true).with_web(true)),
        [
            "read_file",
            "view_image",
            "list_dir",
            "find_files",
            "grep_search",
            "load_skill",
            "code_definition",
            "code_references",
            "code_symbols",
            "code_hover",
            "code_diagnostics",
            "repo_map",
            "web_search",
            "web_fetch",
            "browser",
            "apply_patch",
            "office_create",
            "write_file",
            "edit_file",
            "ast_edit",
            "shell",
            "desktop_windows",
            "desktop_observe",
            "desktop_act",
            "desktop_reflex"
        ]
        .map(str::to_owned)
    );
}

#[tokio::test]
async fn web_fetch_returns_bounded_clean_text() {
    let html = "<html><head><title>T</title><style>body { color: red }</style></head>\n\
        <body class=\"x\">\n<!-- a comment <div> with tags -->\n<h1>Hello &amp; welcome</h1>\n\
        <p>First   paragraph\nwith   <b>bold</b> text &lt;tag&gt; &#65;&#x42; &nbsp;end</p>\n\
        <p>a < b and a <b>c</b></p>\n<ul><li>one</li><li>two</li></ul>\n\n<br>\n<br/>\n\
        <div>after</div>\n<script>var s = 1 < 2; document.write(\"<p>x</p>\");</script>\n</body></html>\n";
    assert_eq!(
        html_to_text(html),
        "T\nHello & welcome\nFirst paragraph\nwith bold text <tag> AB end\n\
         a < b and a c\none\ntwo\nafter"
    );
    assert_eq!(html_to_text("<p>keep</p><script>unterminated"), "keep");
    assert_eq!(
        html_to_text("<P>Keep</P><STYLE>x</STYLE>more"),
        "Keep\nmore"
    );
    assert_eq!(
        html_to_text("a &unknown; &#xZZ; &#1114112; &amp;lt; b"),
        "a &unknown; &#xZZ; &#1114112; &lt; b"
    );
    assert_eq!(html_to_text("x&amp;&amp;y"), "x&&y");
    // A quoted attribute value may hold `>`; the tag ends after its real `>`.
    assert_eq!(html_to_text("<div title=\"a>b\">c</div>"), "c");
    assert_eq!(html_to_text("<p title='x>y'>keep</p>"), "keep");
    // A custom element named `script-…` is not the end of a script block.
    assert_eq!(
        html_to_text("<p>a</p><script>x</script-foo>y</script>tail"),
        "a\ntail"
    );
    // Nor is one whose name merely starts with `script` a script block.
    assert_eq!(
        html_to_text("<script_widget>visible</script_widget><p>also visible</p>tail"),
        "visiblealso visible\ntail"
    );
    // A `</` followed by a multi-byte character inside a script is a candidate that did
    // not match, not the end of the scan.
    assert_eq!(html_to_text("<script>x</aaaaé</script>b"), "b");
    // Comments are removed where they start: one holding `<script>` does not swallow the
    // text after it, and one inside a script does not end the script.
    assert_eq!(
        html_to_text("<!-- <script> -->visible<br><b>x</b>"),
        "visible\nx"
    );
    assert_eq!(
        html_to_text("<script>var s = '<!-- oops';</script>after"),
        "after"
    );
    assert_eq!(
        html_to_text("<script>var s = '<!-- oops';</script>after<br>y"),
        "after\ny"
    );
    // An empty comment closed abruptly ends at its `>`; a longer one runs to `-->`.
    assert_eq!(html_to_text("<!-->a<!--->b<!-- c -->d"), "abd");
    // A quoted `>` on an end tag does not end a script block early.
    assert_eq!(html_to_text("<script>x</script data-note=\">\">y"), "y");
    // Entities are decoded after stripping, so escaped markup stays literal.
    assert_eq!(
        html_to_text("&lt;script&gt;no&lt;/script&gt;"),
        "<script>no</script>"
    );
    assert_eq!(html_to_text("&amp;lt;script&amp;gt;"), "&lt;script&gt;");
    assert_eq!(
        html_to_text("line1\r\n\t\tline2\u{7}\n\n\nline3  \n"),
        "line1\nline2\nline3"
    );
    assert_eq!(tidy_text("  a\t b  \n\n c\n"), "a b\nc");
    assert_eq!(clip_chars("héllo wörld", 6), "héllo \n[truncated]");
    assert_eq!(clip_chars("héllo", 5), "héllo");
    assert_eq!(clip_chars("héllo", 10), "héllo");
    let clipped = clip_chars(&"é".repeat(OUTPUT_LIMIT), 100_000);
    assert!(clipped.ends_with("\n[truncated]"));
    assert!(clipped.len() <= OUTPUT_LIMIT);

    let page = html.to_owned();
    let served = |max_chars: usize| {
        let url = serve_once(Some(raw_response(
            "200 OK",
            "text/html; charset=utf-8",
            &[],
            page.as_bytes(),
        )));
        fetch_pinned(plain_client(), Url::parse(&url).unwrap(), max_chars)
    };
    assert_eq!(served(8000).await.unwrap(), html_to_text(&page));
    assert_eq!(served(10).await.unwrap(), "T\nHello & \n[truncated]");
    // A page that prints somebody's key or a long hash does not pass it on.
    let leaked = "key sk-proj-abcdefghijklmnop1234 and commit 0123456789abcdef0123456789abcdef01234567 plus words";
    let url = serve_once(Some(raw_response(
        "200 OK",
        "text/plain",
        &[],
        leaked.as_bytes(),
    )));
    assert_eq!(
        fetch_pinned(plain_client(), Url::parse(&url).unwrap(), 8000)
            .await
            .unwrap(),
        "key [redacted] and commit [redacted] plus words"
    );

    let target = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    target.set_nonblocking(true).unwrap();
    let redirect = format!("http://{}/elsewhere", target.local_addr().unwrap());
    let url = serve_once(Some(raw_response(
        "302 Found",
        "text/html",
        &[("Location", &redirect)],
        b"",
    )));
    assert_eq!(
        fetch_pinned(plain_client(), Url::parse(&url).unwrap(), 8000)
            .await
            .unwrap_err()
            .to_string(),
        "web_fetch: HTTP status 302"
    );
    assert!(matches!(
        target.accept(),
        Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock
    ));
    let url = serve_once(Some(raw_response(
        "404 Not Found",
        "text/html",
        &[],
        b"<h1>nope</h1>",
    )));
    assert_eq!(
        fetch_pinned(plain_client(), Url::parse(&url).unwrap(), 8000)
            .await
            .unwrap_err()
            .to_string(),
        "web_fetch: HTTP status 404"
    );

    let url = serve_once(Some(raw_response("200 OK", "image/png", &[], b"\x89PNG")));
    assert_eq!(
        fetch_pinned(plain_client(), Url::parse(&url).unwrap(), 8000)
            .await
            .unwrap_err()
            .to_string(),
        "web_fetch: unsupported content type"
    );
    let url = serve_once(Some(raw_response(
        "200 OK",
        "application/octet-stream",
        &[],
        b"binary",
    )));
    assert_eq!(
        fetch_pinned(plain_client(), Url::parse(&url).unwrap(), 8000)
            .await
            .unwrap_err()
            .to_string(),
        "web_fetch: unsupported content type"
    );

    let url = serve_once(Some(raw_response(
        "200 OK",
        "text/plain",
        &[],
        &vec![b'x'; WEB_BODY + 1],
    )));
    assert_eq!(
        fetch_pinned(plain_client(), Url::parse(&url).unwrap(), 8000)
            .await
            .unwrap_err()
            .to_string(),
        "web_fetch: response exceeds 512 KiB"
    );
    let url = serve_once(Some(raw_response(
        "200 OK",
        "text/plain; charset=utf-8",
        &[],
        &vec![b'y'; WEB_BODY - 1],
    )));
    assert_eq!(
        fetch_pinned(plain_client(), Url::parse(&url).unwrap(), 8000)
            .await
            .unwrap(),
        format!("{}\n[truncated]", "y".repeat(8000))
    );

    let url = serve_once(None);
    let slow = Client::builder()
        .redirect(Policy::none())
        .timeout(Duration::from_millis(300))
        .build()
        .unwrap();
    assert_eq!(
        fetch_pinned(slow, Url::parse(&url).unwrap(), 8000)
            .await
            .unwrap_err()
            .to_string(),
        "web_fetch: timed out (15s)"
    );
}

fn added(root: &Root, extra: &Root, write: bool) -> (Tools, String) {
    let alias = extra.0.canonicalize().unwrap();
    let tools = root.tools(write, false).with_dir(&alias).unwrap();
    (
        tools,
        alias.file_name().unwrap().to_str().unwrap().to_owned(),
    )
}

async fn read(tools: &Tools, path: String) -> crate::Result<String> {
    call(tools, "read_file", json!({ "path": path })).await
}

#[tokio::test]
async fn added_directories_are_reachable_by_alias_and_absolute_prefix_only() {
    let root = Root::new();
    let extra = Root::new();
    let outside = Root::new();
    std::fs::write(root.0.join("main.txt"), "main").unwrap();
    std::fs::create_dir(extra.0.join("sub")).unwrap();
    std::fs::write(extra.0.join("notes.txt"), "extra notes").unwrap();
    std::fs::write(extra.0.join("sub/deep.txt"), "deep").unwrap();
    std::fs::write(outside.0.join("secret"), "SECRET").unwrap();
    symlink(outside.0.join("secret"), extra.0.join("link")).unwrap();
    symlink(&outside.0, extra.0.join("escape")).unwrap();
    std::fs::hard_link(outside.0.join("secret"), extra.0.join("hard")).unwrap();
    let (tools, alias) = added(&root, &extra, true);
    let at = |name: &str| format!("@{alias}/{name}");
    assert_eq!(tools.root_path(), root.0.canonicalize().unwrap());
    assert_eq!(
        tools.extra_dirs(),
        vec![(alias.clone(), extra.0.canonicalize().unwrap())]
    );
    assert_eq!(read(&tools, at("notes.txt")).await.unwrap(), "1: extra notes\n");
    assert_eq!(read(&tools, at("sub/deep.txt")).await.unwrap(), "1: deep\n");
    assert_eq!(read(&tools, at("./sub/deep.txt")).await.unwrap(), "1: deep\n");
    assert_eq!(
        read(
            &tools,
            extra
                .0
                .join("sub/deep.txt")
                .canonicalize()
                .unwrap()
                .to_str()
                .unwrap()
                .to_owned()
        )
        .await
        .unwrap(),
        "1: deep\n"
    );
    for path in [
        at("../secret"),
        at("sub/../../secret"),
        at("./sub/../sub/deep.txt"),
        "@nope/notes.txt".to_owned(),
        "@".to_owned(),
        outside.0.join("secret").to_str().unwrap().to_owned(),
        format!("{}/notes.txt", outside.0.canonicalize().unwrap().display()),
    ] {
        let error = read(&tools, path.clone()).await.unwrap_err();
        assert!(
            matches!(
                error.to_string().as_str(),
                "未知工作区别名" | "path must be relative and cannot traverse parents"
            ) || error.to_string().contains("does not exist"),
            "{path}: {error}"
        );
        assert!(!error.to_string().contains("SECRET"), "{path}");
    }
    for path in [at("link"), at("hard"), at("escape/secret"), at("link/")] {
        assert!(read(&tools, path.clone()).await.is_err(), "{path}");
    }
    // A workspace-local absolute path is one spelling of the same relative path.
    let absolute = |path: std::path::PathBuf| {
        path.canonicalize().unwrap().to_str().unwrap().to_owned()
    };
    assert_eq!(read(&tools, absolute(root.0.join("main.txt"))).await.unwrap(), "1: main\n");
    assert_eq!(
        read(&tools, format!(r"\\?\{}", absolute(root.0.join("main.txt")))).await.unwrap(),
        "1: main\n"
    );
    assert_eq!(
        read(&tools, absolute(extra.0.join("sub/deep.txt"))).await.unwrap(),
        "1: deep\n"
    );
    assert_eq!(
        std::fs::read_to_string(outside.0.join("secret")).unwrap(),
        "SECRET"
    );
    assert_eq!(
        call(&tools, "list_dir", json!({"path": at(".")}))
            .await
            .unwrap(),
        list(&["escape", "hard", "link", "notes.txt", "sub"])
    );
    assert_eq!(
        call(&tools, "list_dir", json!({"path": format!("@{alias}")}))
            .await
            .unwrap(),
        list(&["escape", "hard", "link", "notes.txt", "sub"])
    );
    assert_eq!(
        call(&tools, "list_dir", json!({"path": at("sub/.")}))
            .await
            .unwrap(),
        list(&["deep.txt"])
    );
    assert!(
        call(&tools, "list_dir", json!({"path": at("escape")}))
            .await
            .is_err()
    );
    assert!(
        call(&tools, "list_dir", json!({"path": at("link")}))
            .await
            .is_err()
    );
    assert_eq!(
        grep(&tools, json!({"query":"deep", "path": at("sub")})).await,
        format!("@{alias}/sub/deep.txt:1: deep\n")
    );
    assert_eq!(
        grep(&tools, json!({"query":"extra", "path": at("notes.txt")})).await,
        format!("@{alias}/notes.txt:1: extra notes\n")
    );
    let absolute = extra.0.join("sub").canonicalize().unwrap();
    assert_eq!(
        grep(&tools, json!({"query":"deep", "path": absolute})).await,
        format!("{}{}deep.txt:1: deep\n", absolute.display(), '/')
    );
    assert_eq!(grep(&tools, json!({"query":"deep"})).await, "No matches.");
    assert_eq!(
        call(
            &tools,
            "grep_search",
            json!({"query":"deep", "path":"@nope"})
        )
        .await
        .unwrap_err()
        .to_string(),
        "未知工作区别名"
    );
    assert_eq!(find(&tools, "notes").await, list(&[]));
    assert_eq!(find(&tools, "main").await, list(&["main.txt"]));
    assert!(tools.completions("notes").is_empty());
    assert_eq!(tools.completions("main"), vec!["main.txt".to_owned()]);

    call(
        &tools,
        "write_file",
        json!({"path": at("new/dir/file.txt"), "content":"written"}),
    )
    .await
    .unwrap();
    assert_eq!(
        std::fs::read_to_string(extra.0.join("new/dir/file.txt")).unwrap(),
        "written"
    );
    assert_eq!(
        call(
            &tools,
            "edit_file",
            json!({"path": at("notes.txt"), "target":"extra", "replacement":"EDITED"})
        )
        .await
        .unwrap(),
        "File edited."
    );
    assert_eq!(
        std::fs::read_to_string(extra.0.join("notes.txt")).unwrap(),
        "EDITED notes"
    );
    for path in [at("escape/secret"), at("link"), at("hard"), at("../x")] {
        assert!(
            call(&tools, "write_file", json!({"path": path, "content":"x"}))
                .await
                .is_err(),
            "{path}"
        );
    }
    assert_eq!(
        std::fs::read_to_string(outside.0.join("secret")).unwrap(),
        "SECRET"
    );
    assert_eq!(std::fs::read_dir(&outside.0).unwrap().count(), 1);

    let (ro, alias) = added(&root, &extra, false);
    for (name, args) in [
        (
            "write_file",
            json!({"path": format!("@{alias}/ro.txt"), "content":"x"}),
        ),
        (
            "edit_file",
            json!({"path": format!("@{alias}/notes.txt"), "target":"a", "replacement":"b"}),
        ),
    ] {
        let error = call(&ro, name, args).await.unwrap_err();
        assert!(error.to_string().contains("permission"), "{error}");
    }
    assert!(!extra.0.join("ro.txt").exists());
    assert_eq!(
        read(&ro, format!("@{alias}/notes.txt")).await.unwrap(),
        "1: EDITED notes\n"
    );
    assert!(
        call(&ro, "list_dir", json!({"path": format!("@{alias}/link")}))
            .await
            .is_err()
    );
}

#[test]
fn with_dir_rejects_links_files_duplicates_and_alias_conflicts() {
    let root = Root::new();
    let file = Root::new();
    std::fs::write(file.0.join("f"), "x").unwrap();
    symlink(&file.0, root.0.join("dirlink")).unwrap();
    symlink(file.0.join("f"), root.0.join("filelink")).unwrap();
    let tools = root.tools(false, false);
    for (path, expected) in [
        (root.0.join("dirlink"), "附加目录不能是符号链接"),
        (root.0.join("filelink"), "附加目录不能是符号链接"),
        (file.0.join("f"), "附加目录不存在或不是目录"),
        (root.0.join("missing"), "附加目录不存在或不是目录"),
        (root.0.clone(), "目录已在工作区中"),
    ] {
        assert_eq!(
            tools.clone().with_dir(&path).unwrap_err().to_string(),
            expected,
            "{}",
            path.display()
        );
    }
    assert!(tools.extra_dirs().is_empty());
    std::fs::create_dir_all(root.0.join("x/same")).unwrap();
    std::fs::create_dir_all(root.0.join("y/same")).unwrap();
    let tools = tools.with_dir(&root.0.join("x/same")).unwrap();
    assert_eq!(tools.extra_dirs().len(), 1);
    for path in [root.0.join("x/same"), root.0.join("x/./same")] {
        assert_eq!(
            tools.clone().with_dir(&path).unwrap_err().to_string(),
            "目录已在工作区中",
            "{}",
            path.display()
        );
    }
    assert_eq!(
        tools
            .clone()
            .with_dir(&root.0.join("y/same"))
            .unwrap_err()
            .to_string(),
        "工作区别名冲突：@same"
    );
    assert_eq!(tools.extra_dirs().len(), 1);
    let two = tools.with_dir(&root.0.join("y")).unwrap();
    assert_eq!(two.extra_dirs().len(), 2);
    assert_eq!(two.root_path(), root.0.canonicalize().unwrap());
}

#[tokio::test]
async fn shell_drains_output_past_limit_without_killing_child() {
    let root = Root::new();
    let tools = root.tools(true, true);
    let cmd = "printf 'HEAD_MARKER\\n'; i=0; while [ $i -lt 2500 ]; do printf '0123456789abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ01234567890123456789\\n'; i=$((i+1)); done; printf 'TAIL_MARKER\\n'; touch completed.txt";
    let raw = call(&tools, "shell", json!({"command": cmd, "timeout_secs": 15}))
        .await
        .unwrap();
    let parsed: Value = serde_json::from_str(&raw).unwrap();
    assert_eq!(parsed["status"], 0, "{raw}");
    let stdout = parsed["stdout"].as_str().unwrap();
    assert!(stdout.starts_with("HEAD_MARKER\n"), "{stdout}");
    assert!(stdout.contains("output truncated:"), "{stdout}");
    assert!(stdout.ends_with("TAIL_MARKER\n"), "{stdout}");
    assert!(
        root.0.join("completed.txt").exists(),
        "child must run to completion without SIGPIPE"
    );

    let err_cmd = "printf 'ERR_HEAD\\n' >&2; i=0; while [ $i -lt 2000 ]; do printf 'eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee\\n' >&2; i=$((i+1)); done; printf 'ERR_TAIL\\n' >&2; exit 7";
    let raw_err = call(
        &tools,
        "shell",
        json!({"command": err_cmd, "timeout_secs": 15}),
    )
    .await
    .unwrap();
    let parsed_err: Value = serde_json::from_str(&raw_err).unwrap();
    assert_eq!(parsed_err["status"], 7, "{raw_err}");
    let stderr = parsed_err["stderr"].as_str().unwrap();
    assert!(stderr.starts_with("ERR_HEAD\n"));
    assert!(stderr.contains("output truncated:"));
    assert!(stderr.ends_with("ERR_TAIL\n"));
}

#[tokio::test]
async fn community_skill_files_cannot_be_created_or_overwritten() {
    let (workspace, home) = (Root::new(), Root::new());
    let dirs: Vec<_> = [".lyon", ".agents", ".claude", ".codex"].map(|dir| home.0.join(dir).join("skills")).into();
    for dir in &dirs {
        std::fs::create_dir_all(dir.join("demo")).unwrap();
        std::fs::write(dir.join("demo/SKILL.md"), "original").unwrap();
    }
    let tools = workspace.tools(true, false).with_skills_roots(dirs.clone());
    for dir in dirs {
        let path = dir.join("demo/SKILL.md");
        assert!(call(&tools, "read_file", json!({"path": path})).await.unwrap().contains("original"));
        for file in [&path, &dir.join("demo/new")] {
            assert!(call(&tools, "write_file", json!({"path":file, "content":"x"})).await.is_err());
        }
        assert_eq!(std::fs::read_to_string(path).unwrap(), "original");
        assert!(!dir.join("demo/new").exists());
    }
}

#[tokio::test]
async fn read_file_allows_multiple_global_skills_roots_readonly() {
    let root = Root::new();
    let codex = Root::new();
    let agents = Root::new();
    std::fs::create_dir_all(codex.0.join("alpha")).unwrap();
    std::fs::write(codex.0.join("alpha/SKILL.md"), "codex skill content").unwrap();
    std::fs::create_dir_all(agents.0.join("beta")).unwrap();
    std::fs::write(agents.0.join("beta/SKILL.md"), "agents skill content").unwrap();

    let tools = root
        .tools(true, false)
        .with_skills_roots(vec![codex.0.clone(), agents.0.clone()]);

    let codex_file = codex.0.canonicalize().unwrap().join("alpha/SKILL.md");
    let agents_file = agents.0.canonicalize().unwrap().join("beta/SKILL.md");
    assert_eq!(
        call(
            &tools,
            "read_file",
            json!({"path": codex_file.to_str().unwrap()})
        )
        .await
        .unwrap(),
        "1: codex skill content\n"
    );
    assert_eq!(
        call(
            &tools,
            "read_file",
            json!({"path": agents_file.to_str().unwrap()})
        )
        .await
        .unwrap(),
        "1: agents skill content\n"
    );
    // Global skills roots must remain read-only.
    assert!(
        call(
            &tools,
            "write_file",
            json!({"path": codex_file.to_str().unwrap(), "content": "nope"})
        )
        .await
        .is_err()
    );
    assert!(
        call(
            &tools,
            "edit_file",
            json!({"path": agents_file.to_str().unwrap(), "target": "agents", "replacement": "hacked"})
        )
        .await
        .is_err()
    );
}

#[tokio::test]
async fn r64_overwriting_a_file_over_the_write_limit_is_refused_before_any_change() -> crate::Result<()> {
    let root = Root::new();
    let tools = root.tools(true, false);
    let big = vec![b'z'; WRITE_LIMIT + 1];
    std::fs::write(root.0.join("big.txt"), &big).unwrap();
    let error = tools
        .call_recording(
            "write_file",
            &json!({"path":"big.txt","content":"replacement"}).to_string(),
        )
        .await
        .expect_err("the overwrite must be refused");
    assert!(
        error.to_string().contains("refusing to overwrite existing file larger than 1 MiB"),
        "{error}"
    );
    // Nothing was written and no change record was produced that could undo to nothing.
    assert_eq!(std::fs::read(root.0.join("big.txt")).unwrap(), big);
    assert!(!root.0.join("big.txt").to_string_lossy().contains("replacement"));

    // A file exactly at the limit is still overwritten, with its full preimage recorded.
    let edge = vec![b'e'; WRITE_LIMIT];
    std::fs::write(root.0.join("edge.txt"), &edge).unwrap();
    let (out, changes) = tools
        .call_recording(
            "write_file",
            &json!({"path":"edge.txt","content":"small"}).to_string(),
        )
        .await?;
    assert_eq!(out, "File written.");
    assert_eq!(changes.len(), 1);
    assert_eq!(changes[0].before.as_deref(), Some(edge.as_slice()));
    assert_eq!(changes[0].after.as_deref(), Some(b"small".as_slice()));

    // office_create shares the path: an existing oversized target is never clobbered.
    std::fs::write(root.0.join("sheet.xlsx"), &big).unwrap();
    let error = tools
        .call(
            "office_create",
            &json!({"path":"sheet.xlsx","format":"xlsx","sheets":[{"name":"S","rows":[["a"]]}]}).to_string(),
        )
        .await
        .expect_err("the overwrite must be refused");
    assert!(error.to_string().contains("refusing to overwrite"), "{error}");
    assert_eq!(std::fs::read(root.0.join("sheet.xlsx")).unwrap(), big);
    Ok(())
}

#[cfg(all(test, windows))]
mod windows;

#[test]
fn unified_shell_background_with_timeout_and_aliases() {
    let mut call = serde_json::json!({"type":"function","function":{"name":"shell","arguments":serde_json::json!({
        "command":"make","background":true,"timeout_secs":30,
        "sandbox_permissions":"require_escalated","justification":"slow build","cwd":"sub"
    }).to_string()}});
    crate::engine::normalize_unified_call(&mut call).unwrap();
    assert_eq!(call["function"]["name"], "background_run");
    let args: serde_json::Value =
        serde_json::from_str(call["function"]["arguments"].as_str().unwrap()).unwrap();
    assert_eq!(args["timeout_secs"], 30);
    assert_eq!(args["cwd"], "sub");
    assert_eq!(args["justification"], "slow build");
    assert!(args.get("background").is_none());
    let mut extra = serde_json::json!({"type":"function","function":{"name":"shell","arguments":serde_json::json!({"command":"make","background":true,"nope":1}).to_string()}});
    assert!(crate::engine::normalize_unified_call(&mut extra).is_err());
    let map = serde_json::json!({"pattern":"*.rs","path":"src"}).as_object().unwrap().clone();
    crate::tools::files::validate("find_files", &map).unwrap();
    let unknown = serde_json::json!({"pattern":"*.rs","root":"src"}).as_object().unwrap().clone();
    assert!(crate::tools::files::validate("find_files", &unknown).is_err());
    assert_eq!(crate::tools::files::find_scope(Some("src")).unwrap().as_deref(), Some("src/"));
    assert_eq!(crate::tools::files::find_scope(None).unwrap(), None);
    let input = serde_json::json!({"input":"*** Begin Patch\n"});
    crate::tools::files::validate("apply_patch", input.as_object().unwrap()).unwrap();
    assert_eq!(crate::tools::files::patch_argument(&input).unwrap(), "*** Begin Patch\n");
    let patch = serde_json::json!({"patch":"*** Begin Patch\n"});
    assert_eq!(crate::tools::files::patch_argument(&patch).unwrap(), "*** Begin Patch\n");
    assert!(crate::tools::files::patch_argument(&serde_json::json!({})).is_err());
}

#[test]
fn workspace_absolute_and_extended_path_normalization() {
    let root = if cfg!(windows) {
        std::path::PathBuf::from(r"C:\work\ws")
    } else {
        std::path::PathBuf::from("/work/ws")
    };
    let file = if cfg!(windows) {
        r"C:\work\ws\sub\note.txt".to_owned()
    } else {
        "/work/ws/sub/note.txt".to_owned()
    };
    let cases = [
        (file.clone(), "sub/note.txt"),
        (format!(r"\\?\{file}"), "sub/note.txt"),
        (r"@lib\src\x.rs".to_owned(), "@lib/src/x.rs"),
    ];
    for (spelling, expected) in cases {
        let mut args = serde_json::json!({"path": spelling});
        crate::tools::files::normalize_call_path(&root, &mut args);
        assert_eq!(args["path"], expected, "{spelling}");
    }
    let mut untouched = serde_json::json!({"path": "sub/note.txt"});
    crate::tools::files::normalize_call_path(&root, &mut untouched);
    assert_eq!(untouched["path"], "sub/note.txt");
    let map = serde_json::json!({"path": file}).as_object().unwrap().clone();
    assert!(crate::tools::files::validate("read_file", &map).is_ok());
}
