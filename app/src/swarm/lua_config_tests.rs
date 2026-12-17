use super::*;
use serde_json::json;

#[test]
fn keys_become_keymap_keystrokes() {
    assert_eq!(keystroke_variants("cmd+d").unwrap(), vec!["cmd-d"]);
    assert_eq!(
        keystroke_variants("ctrl+alt+left").unwrap(),
        vec!["ctrl-alt-left"]
    );
    assert_eq!(
        keystroke_variants("shift+cmd+d").unwrap(),
        vec!["shift-cmd-D"]
    );
    assert_eq!(keystroke_variants("cmd+D").unwrap(), vec!["cmd-d"]);
    assert_eq!(
        keystroke_variants("shift+5").unwrap(),
        vec!["shift-%", "%", "shift-5"]
    );
    assert_eq!(keystroke_variants("ctrl+[KeyA]").unwrap(), vec!["ctrl-a"]);
    assert!(keystroke_variants("f24").is_err());
    // Every spelling must be one the keymap accepts (it panics on some in debug builds).
    for key in ["shift+cmd+=", "shift+cmd+y", "shift+ctrl+alt+a", "shift+5", "shift+tab", "cmd+D", "ctrl+[KeyA]"] {
        for v in keystroke_variants(key).unwrap() {
            warpui::keymap::Keystroke::parse(&v).unwrap();
        }
    }
    for v in sequence_variants(&["shift+cmd+e".into(), "shift+x".into()]).unwrap() {
        for k in v.split(' ') {
            warpui::keymap::Keystroke::parse(k).unwrap();
        }
    }
}

#[test]
fn sequences_spell_out_each_variant() {
    let v = sequence_variants(&["ctrl+b".into(), "shift+'".into()]).unwrap();
    assert_eq!(v, vec!["ctrl-b shift-\"", "ctrl-b \"", "ctrl-b shift-'"]);
}

#[test]
fn short_names_map_to_the_apps_actions() {
    assert_eq!(
        app_action("pane.split", &json!({"direction": "down"})),
        Ok(Target::App("pane_group:add_down".into()))
    );
    assert_eq!(
        app_action("pane.split", &json!({})),
        Ok(Target::App("pane_group:add_right".into()))
    );
    assert_eq!(
        app_action("tab.goto", &json!({"index": 3})),
        Ok(Target::App("workspace:activate_third_tab".into()))
    );
    assert_eq!(
        app_action("workspace:new_tab", &json!(null)),
        Ok(Target::App("workspace:new_tab".into()))
    );
    assert_eq!(
        app_action(
            "client.mode.enter",
            &json!({"name": "resize", "once": true})
        ),
        Ok(Target::ModeEnter {
            name: "resize".into(),
            once: true
        })
    );
    assert_eq!(
        app_action("scratch", &json!(null)),
        Ok(Target::Custom { name: "scratch".into(), args: json!({}), key: None })
    );
    // A binding's arguments go with the action.
    assert_eq!(
        app_action("open_project", &json!({"name": "web"})),
        Ok(Target::Custom { name: "open_project".into(), args: json!({"name": "web"}), key: None })
    );
    assert_eq!(
        app_action("pane.zoom", &json!(null)),
        Ok(Target::App("pane_group:toggle_maximize_pane".into()))
    );
    assert!(app_action("pane.open", &json!(null)).is_err());
    assert!(app_action("pane.bogus", &json!(null)).is_err());
    assert!(app_action("pane.split", &json!({"direction": "sideways"})).is_err());
}

#[test]
fn keys_for_the_terminal() {
    assert_eq!(key_bytes("ctrl+b").unwrap(), vec![2]);
    assert_eq!(key_bytes("ctrl+l").unwrap(), vec![12]);
    assert_eq!(key_bytes("alt+b").unwrap(), b"\x1bb".to_vec());
    assert_eq!(key_bytes("enter").unwrap(), b"\r".to_vec());
    assert!(key_bytes("ctrl+bogus").is_err());
}

#[test]
fn swarmctls_output_parses() {
    let c = parse(br#"{"path":"/x/init.lua","exists":true,"bindings":[{"key":"resize/left","mode":"resize","keys":["left"],"action":"pane.resize","args":{"direction":"left"},"source":"init.lua:3"}],"removals":[],"modes":{"resize":{"exclusive":true}},"actions":{"dev":{"name":"dev","title":"Dev","category":"Actions","keywords":[],"args":null,"repeats":false,"hidden":false,"source":"init.lua:5"}},"settings":{"keys.prefix":"ctrl-b"},"diagnostics":[{"level":"error","source":"init.lua:9","message":"bad"}]}"#).unwrap();
    assert_eq!(c.bindings[0].mode.as_deref(), Some("resize"));
    assert!(c.modes["resize"].exclusive);
    assert_eq!(c.errors().count(), 1);
}

#[test]
fn modes_stack_and_once_leaves() {
    MODES.lock().unwrap().clear();
    enter_mode("a", false);
    enter_mode("b", true);
    after_key_in("b");
    assert_eq!(
        MODES.lock().unwrap().last().map(|m| m.0.clone()),
        Some("a".to_string())
    );
    exit_mode(true);
    assert!(MODES.lock().unwrap().is_empty());
}

#[test]
fn what_scripts_ask_of_the_app() {
    assert_eq!(
        app_request("pane.open", &json!({"direction": "down", "focus": false, "beside": "s1"})),
        Ok(AppRequest::OpenPane { direction: "down", focus: false, beside: Some("s1".into()) })
    );
    assert_eq!(app_request("tab.open", &json!({})), Ok(AppRequest::OpenTab { focus: true }));
    assert_eq!(app_request("pane.focus", &json!({})), Ok(AppRequest::Focus));
    assert_eq!(
        app_request("pane.focus", &json!({"direction": "left"})),
        Ok(AppRequest::Run(Target::App("pane_group:navigate_left".into())))
    );
    assert_eq!(
        app_request("config.reload", &json!({})),
        Ok(AppRequest::Run(Target::App("swarm:reload_config".into())))
    );
    assert!(app_request("scratch", &json!({})).is_err());
    assert!(app_request("pane.open", &json!({"direction": "sideways"})).is_err());
}

/// Every short name swarmctl accepts for the app is one the app knows (the
/// list in swarm-term's crates/swarmctl/src/lua/config.rs, APP_ACTIONS).
#[test]
fn the_app_knows_every_name_swarmctl_allows() {
    let names = [
        "client.mode.enter", "client.mode.exit", "client.mode.exit_all", "client.tab.close",
        "client.tab.goto", "client.tab.new", "client.tab.next", "client.tab.previous",
        "client.window.new", "config.reload", "font.bigger", "font.reset", "font.smaller",
        "host.connect", "pane.clear", "pane.close", "pane.find", "pane.focus", "pane.hints", "pane.navigate",
        "pane.next", "pane.open", "pane.prev", "pane.previous", "pane.rename", "pane.resize",
        "pane.send_key", "pane.split", "pane.zoom", "session.new", "session.open", "session.switch",
        "settings.open", "tab.close", "tab.goto", "tab.new", "tab.next", "tab.open", "tab.prev",
        "tab.previous", "tab.rename", "window.close", "window.new",
    ];
    let args = json!({"name": "m", "key": "x", "index": 1});
    for name in names {
        assert!(app_request(name, &args).is_ok(), "{name}: {:?}", app_request(name, &args));
    }
}

#[test]
fn link_rules_open_urls_files_and_actions() {
    let groups = |g: &[&str]| -> Vec<Option<String>> { g.iter().map(|s| Some(s.to_string())).collect() };
    let url = LinkRule { pattern: String::new(), open: "url".into(), target: Some("https://x.test/issues/$1?q=$9".into()) };
    assert_eq!(
        link_target(&url, &groups(&["#12", "12"]), None),
        Some(LinkTarget::Url("https://x.test/issues/12?q=".into()))
    );
    let bad = LinkRule { target: Some("$1".into()), ..url.clone() };
    assert_eq!(link_target(&bad, &groups(&["x", "javascript:alert(1)"]), None), None);
    let file = LinkRule { pattern: String::new(), open: "file".into(), target: None };
    assert_eq!(
        link_target(&file, &groups(&["src/a.rs:3:7", "src/a.rs", "3", "7"]), Some(Path::new("/r"))),
        Some(LinkTarget::File { path: "/r/src/a.rs".into(), line: Some(3), column: Some(7) })
    );
    assert_eq!(link_target(&file, &groups(&["a.rs"]), None), None, "relative, with no folder");
    let action = LinkRule { pattern: String::new(), open: "action".into(), target: Some("show".into()) };
    assert_eq!(
        link_target(&action, &groups(&["JIRA-1", "1"]), None),
        Some(LinkTarget::Action { name: "show".into(), args: json!({ "match": "JIRA-1", "groups": { "0": "JIRA-1", "1": "1" } }) })
    );
}

#[test]
fn segments_show_left_ones_first_with_their_labels() {
    set_segments(&[
        SegmentDef { name: "ci".into(), label: None, align: "right".into() },
        SegmentDef { name: "git".into(), label: Some("on".into()), align: "left".into() },
    ]);
    let meta: BTreeMap<String, String> = [
        ("segment.ci", "passing"),
        ("segment.git", "main"),
        ("segment.extra", "x\u{7}y"),
        ("segment.empty", ""),
        ("badge", "b"),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_string(), v.to_string()))
    .collect();
    assert_eq!(segments_for(&meta), vec!["on main", "passing", "xy"]);
    set_segments(&[]);
}

#[test]
fn a_new_configuration_is_made_once() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("swarm/init.lua");
    create_if_missing(&path).unwrap();
    // Only comments: it sets nothing until something is uncommented.
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(text.lines().all(|l| l.is_empty() || l.starts_with("--")));

    std::fs::write(&path, "mine").unwrap();
    create_if_missing(&path).unwrap();
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "mine");
}
