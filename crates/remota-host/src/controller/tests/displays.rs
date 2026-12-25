use super::*;

const SIZE: &str = "1920x1080 hidpi=true";

fn size() -> Value {
    json!({ "width": 1920, "height": 1080, "hiDPI": true })
}

fn add(body: Value) -> HostRequest {
    local("POST", "/api/displays", body)
}

fn mode(id: &str, body: Value) -> HostRequest {
    tailnet_from(
        "100.64.0.99",
        "POST",
        &format!("/api/displays/{id}/mode"),
        body,
    )
}

#[test]
fn a_virtual_display_is_added_and_removed() {
    let b = Bench::new();
    b.script
        .fail("restore_virtual", PlatformError::internal("gone"));
    assert!(b.host.restore_virtual_display().is_err());
    b.script.take();
    let row = b.ok(add(with(size(), "refreshRate", 120)));
    assert_eq!(
        (&row["id"], &row["pixelWidth"]),
        (&json!("virtual"), &json!(3840))
    );
    assert_eq!(
        b.host.display_error(),
        None,
        "adding one clears the error from startup"
    );

    let remove = |id: &str| local("DELETE", &format!("/api/displays/{id}"), Value::Null);
    b.refused(remove("main-uuid"), 404, "Virtual display not found.");
    b.refused(remove("gone"), 404, "Virtual display not found.");
    assert_eq!(b.ok(remove("virtual")), json!({}));
    b.refused(remove("virtual"), 404, "Virtual display not found.");
    assert_eq!(
        b.script.take(),
        [format!("set_virtual {SIZE}@120"), "remove_virtual".into()]
    );
}

#[test]
fn bad_virtual_displays_are_refused() {
    let b = Bench::new();
    for body in [
        json!({}),
        with(size(), "width", "1920"),
        with(size(), "height", 1.5),
        with(size(), "hiDPI", 1),
    ] {
        b.refused(add(body), 400, "Supply width, height and hiDPI.");
    }
    b.refused(add(json!("x")), 400, "Invalid JSON object.");
    b.refused(
        add(with(size(), "refreshRate", "60")),
        400,
        "Invalid refreshRate.",
    );
    b.refused(
        add(with(size(), "refreshRate", 0)),
        400,
        "Invalid refreshRate.",
    );
    let limit = "Display dimensions must be between 1 and 4096 pixels per side.";
    b.refused(add(with(size(), "width", 5000)), 400, limit);
    assert_eq!(b.script.take(), Vec::<String>::new());

    b.script.fail(
        "set_virtual",
        PlatformError::new("A virtual display change is in progress.", 409),
    );
    b.refused(add(size()), 409, "A virtual display change is in progress.");
    b.script.recover();
    b.displays.loses_virtual.store(true, SeqCst);
    b.refused(add(size()), 500, "The virtual display is unavailable.");
}

#[test]
fn a_display_is_matched_to_the_viewer_and_restored() {
    let b = Bench::new();
    assert_eq!(
        b.ok(mode("main-uuid", with(size(), "refreshRate", 59.94)))["id"],
        "main-uuid"
    );
    assert_eq!(
        b.ok(mode(
            "main-uuid",
            json!({ "restore": true, "width": "ignored" })
        ))["id"],
        "main-uuid"
    );
    assert_eq!(
        b.script.take(),
        [
            &format!("match_mode 1 {SIZE}@59.94"),
            "refresh_display_geometry 1",
            "restore_mode 1",
            "refresh_display_geometry 1"
        ]
    );
}

#[test]
fn bad_modes_are_refused() {
    let b = Bench::new();
    let unavailable = "This display is unavailable.";
    b.refused(mode("gone", size()), 404, unavailable);
    b.refused(mode("a/b", size()), 404, unavailable);
    b.refused(mode("", size()), 404, unavailable);
    b.refused(mode("main-uuid", json!("x")), 400, "Invalid JSON object.");
    let supply = "Supply width, height and hiDPI, or request restore.";
    for (body, error) in [
        (json!({}), supply),
        (json!({ "width": null, "height": "x" }), supply),
        (json!({ "width": 1920, "height": 1080 }), supply),
        (json!({ "width": 1920, "height": "x" }), "Invalid height."),
        (with(size(), "hiDPI", "x"), "Invalid hiDPI."),
        (json!({ "restore": 1 }), "Invalid restore."),
        (
            json!({ "restore": true, "refreshRate": -1 }),
            "Invalid refreshRate.",
        ),
        (
            with(size(), "width", 0),
            "The display size must be positive.",
        ),
        (
            with(size(), "height", -5),
            "The display size must be positive.",
        ),
    ] {
        b.refused(mode("main-uuid", body), 400, error);
    }
    let huge = with(size(), "width", 5000);
    b.ok(mode("main-uuid", huge.clone()));
    b.displays.has_virtual.store(true, SeqCst);
    let limit = "Display dimensions must be between 1 and 4096 pixels per side.";
    b.refused(mode("virtual", huge), 400, limit);
    b.ok(mode("virtual", json!({ "restore": true })));

    b.script.fail(
        "match_mode",
        PlatformError::new("Unsupported display mode", 422),
    );
    b.refused(mode("main-uuid", size()), 422, "Unsupported display mode");
    b.script.recover();
    b.refused(mode("unplugged", size()), 404, unavailable);
}

#[test]
fn modes_are_put_back_after_the_last_viewer_leaves() {
    let b = Bench::with_restore_delay(Duration::from_millis(30));
    let (first, second) = (b.open_session(PEER_A), b.open_session(PEER_B));
    b.ok(local(
        "DELETE",
        &format!("/api/sessions/{first}"),
        Value::Null,
    ));
    std::thread::sleep(Duration::from_millis(60));
    assert!(!b.script.contains("restore_matched_modes"));
    b.ok(local(
        "DELETE",
        &format!("/api/sessions/{second}"),
        Value::Null,
    ));
    assert!(wait_until(|| b.script.contains("restore_matched_modes")));
}

#[test]
fn a_viewer_that_comes_back_in_time_keeps_the_mode() {
    let b = Bench::with_restore_delay(Duration::from_millis(250));
    let id = b.open_session(PEER_A);
    b.ok(local("DELETE", &format!("/api/sessions/{id}"), Value::Null));
    b.open_session(PEER_A);
    std::thread::sleep(Duration::from_millis(500));
    assert!(!b.script.contains("restore_matched_modes"));
}

#[test]
fn a_display_change_replaces_a_pending_restore_unless_it_fails() {
    let b = Bench::with_restore_delay(Duration::from_millis(250));
    let open_and_close = || {
        let id = b.open_session(PEER_A);
        b.ok(local("DELETE", &format!("/api/sessions/{id}"), Value::Null));
    };
    open_and_close();
    b.ok(mode("main-uuid", size()));
    std::thread::sleep(Duration::from_millis(500));
    assert!(!b.script.contains("restore_matched_modes"));

    open_and_close();
    b.script.fail(
        "match_mode",
        PlatformError::new("Unsupported display mode", 422),
    );
    b.refused(mode("main-uuid", size()), 422, "Unsupported display mode");
    assert!(wait_until(|| b.script.contains("restore_matched_modes")));
}
