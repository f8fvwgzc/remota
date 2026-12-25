use std::collections::HashMap;

use remota_core::traits::DropResult;

use super::*;

fn probe(query: &[(&str, &str)]) -> HostRequest {
    let query: HashMap<_, _> = query
        .iter()
        .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
        .collect();
    HostRequest {
        query,
        ..local("GET", "/api/drop-target", Value::Null)
    }
}

fn clipboard(body: Value) -> HostRequest {
    local("POST", "/api/clipboard", body)
}

#[test]
fn a_drop_target_needs_finite_coordinates() {
    let b = Bench::new();
    let missing = "Supply finite x and y coordinates.";
    for query in [
        &[("x", "0.5")][..],
        &[("x", "nan"), ("y", "0.5")],
        &[("x", "0.5"), ("y", "inf")],
        &[("x", "a"), ("y", "0.5")],
        &[],
    ] {
        b.refused(probe(query), 400, missing);
    }
    let post = |body| local("POST", "/api/drop-target", body);
    b.refused(post(json!({ "x": 0.5 })), 400, missing);
    b.refused(post(json!({ "x": "0.5", "y": true })), 400, missing);
    b.refused(post(json!("[")), 400, "Invalid JSON object.");
    assert_eq!(b.script.take(), Vec::<String>::new());
}

#[test]
fn a_drop_target_is_probed_on_the_given_display() {
    let b = Bench::new();
    b.displays.has_virtual.store(true, SeqCst);
    let desktop = json!({ "kind": "desktop", "label": "Desktop", "pasteShortcut": "⌘V" });
    assert_eq!(
        b.ok(probe(&[
            ("x", "0.5"),
            ("y", "0.25"),
            ("display", "virtual")
        ])),
        desktop
    );
    assert_eq!(
        b.ok(probe(&[("x", "0.5"), ("y", "0.25"), ("display", "gone")])),
        desktop
    );
    let post = json!({ "x": 0.25, "y": 1, "display": "virtual" });
    assert_eq!(b.ok(local("POST", "/api/drop-target", post)), desktop);
    b.ok(local("POST", "/api/drop-target", json!({ "x": 0, "y": 0 })));
    assert_eq!(
        b.script.take(),
        [
            "probe 0.5 0.25 9",
            "probe 0.5 0.25 1",
            "probe 0.25 1 9",
            "probe 0 0 1"
        ]
    );
}

#[test]
fn a_probed_folder_may_receive_uploads() {
    let b = Bench::new();
    *b.drops.folder.lock() = Some("/Users/me/Work".into());
    let target = b.ok(probe(&[("x", "0"), ("y", "0")]));
    assert_eq!(
        (&target["kind"], &target["path"]),
        (&json!("folder"), &json!("/Users/me/Work"))
    );
    assert!(b.script.contains("register_probed_folder /Users/me/Work"));
}

#[test]
fn text_and_html_go_to_the_clipboard() {
    let b = Bench::new();
    assert_eq!(
        b.ok(local("GET", "/api/clipboard", Value::Null)),
        json!({ "text": "copied" })
    );
    assert_eq!(
        b.ok(clipboard(
            json!({ "html": "<b>a</b>", "text": "a", "files": ["f"] })
        )),
        json!({})
    );
    b.ok(clipboard(json!({ "text": "" })));
    assert_eq!(
        b.script.take(),
        [
            "set_clipboard_content Some(\"a\") Some(\"<b>a</b>\")",
            "set_clipboard_content Some(\"\") None"
        ]
    );
    b.script.fail(
        "set_clipboard_content",
        PlatformError::new("Clipboard content too large.", 413),
    );
    b.refused(
        clipboard(json!({ "text": "a" })),
        413,
        "Clipboard content too large.",
    );
    b.refused(clipboard(json!("nope")), 400, "Invalid JSON object.");
    let expected = "Expected clipboard text, html, or files.";
    for body in [
        json!({}),
        json!({ "text": 1 }),
        json!({ "files": "a" }),
        json!({ "files": ["a", 1] }),
    ] {
        b.refused(clipboard(body), 400, expected);
    }
}

#[test]
fn files_without_a_place_only_go_to_the_clipboard() {
    let b = Bench::new();
    for body in [
        json!({ "files": ["a", "b"] }),
        json!({ "files": ["a", "b"], "paste": false, "x": 0.5, "y": 0.5 }),
        json!({ "files": ["a", "b"], "paste": true, "x": 0.5 }),
    ] {
        assert_eq!(b.ok(clipboard(body)), json!({}));
        assert_eq!(
            b.script.take(),
            ["resolve_clipboard_files a,b", "write_clipboard_files 2"]
        );
    }
}

#[test]
fn files_are_dropped_natively_or_pasted_instead() {
    let b = Bench::new();
    let body =
        json!({ "files": ["a", "b"], "paste": true, "x": 0.5, "y": 0.25, "display": "main-uuid" });
    assert_eq!(
        b.ok(clipboard(body.clone())),
        json!({ "pasted": true, "dropped": false })
    );
    assert_eq!(
        b.script.take(),
        [
            "resolve_clipboard_files a,b",
            "drop_files 2 0.5 0.25 1",
            "write_clipboard_files 2",
            "paste_at 0.5 0.25 1"
        ]
    );

    *b.drops.native.lock() = Some(DropResult {
        dropped: true,
        ..Default::default()
    });
    assert_eq!(
        b.ok(clipboard(body.clone())),
        json!({ "pasted": false, "dropped": true })
    );
    *b.drops.native.lock() = Some(DropResult {
        pending: true,
        ..Default::default()
    });
    assert_eq!(
        b.ok(clipboard(body.clone())),
        json!({ "pasted": false, "dropped": false, "pending": true })
    );
    assert!(!b.script.contains("write_clipboard_files 2"));

    b.script.fail(
        "resolve_clipboard_files",
        PlatformError::new("File not found.", 404),
    );
    b.refused(clipboard(body), 404, "File not found.");
}
