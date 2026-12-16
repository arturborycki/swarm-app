use super::*;

fn line(rows: &[&str]) -> Line {
    let mut line = Line::default();
    for (i, text) in rows.iter().enumerate() {
        let cells = text.chars().enumerate().map(|(col, c)| (col, c, None)).collect();
        line.push(SwarmTextRow { row: 10 + i, cells, wraps: i + 1 < rows.len() });
    }
    line
}

fn texts(line: &Line, files: &mut Files) -> Vec<String> {
    find(line, &[], |_, _| String::new(), |w| files.target(w)).iter().map(|f| f.target.text().to_string()).collect()
}

fn remote() -> Files {
    Files { folder: None, now: None, home: None, lookups: 0 }
}

#[test]
fn links_lose_the_sentence_around_them() {
    let found = |s: &str| texts(&line(&[s]), &mut remote());
    assert_eq!(found("See https://example.com/a?b=1, (https://example.com/x_(y)) and <http://localhost:5173/>."), [
        "https://example.com/a?b=1",
        "https://example.com/x_(y)",
        "http://localhost:5173/"
    ]);
    assert_eq!(found("│ https://example.com/pull/12 │"), ["https://example.com/pull/12"]);
    assert!(found("nothing to see here, 1/2 and/or yes://").is_empty());
}

#[test]
fn commits_are_not_just_any_hex() {
    let found = |s: &str| texts(&line(&[s]), &mut remote());
    assert_eq!(found("commit 976653f5a (HEAD) c8b274c: fix"), ["976653f5a", "c8b274c"]);
    assert_eq!(found("ab".repeat(20).as_str()), ["ab".repeat(20)]);
    assert!(found("1234567 defaced 0199a7c4-1b2c-7def-8123-456789abcdef #a1b2c3d").is_empty());
}

#[test]
fn files_that_exist_are_found_with_their_line() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join("src")).unwrap();
    std::fs::write(dir.path().join("src/main.rs"), "").unwrap();
    std::fs::write(dir.path().join("README.md"), "").unwrap();
    let mut files = Files { folder: Some("/".into()), now: Some(dir.path().into()), home: Some(dir.path().into()), lookups: 0 };
    let l = line(&["  --> src/main.rs:12:5, README.md. src gone.rs src/gone.rs ~/src/ b/src/main.rs"]);
    let found = find(&l, &[], |_, _| String::new(), |w| files.target(w));
    let file = |p: &str, line, column, text: &str| Target::File { path: dir.path().join(p), line, column, text: text.into() };
    let targets: Vec<Target> = found.iter().map(|f| f.target.clone()).collect();
    assert_eq!(targets, [
        file("src/main.rs", Some(12), Some(5), "src/main.rs"),
        file("README.md", None, None, "README.md"),
        file("src/", None, None, "~/src/"),
        file("src/main.rs", None, None, "src/main.rs"),
    ]);
    assert_eq!(&l.text[found[3].range.clone()], "src/main.rs");
}

#[test]
fn paths_on_another_machine_must_look_like_one() {
    let found = |s: &str| texts(&line(&[s]), &mut remote());
    assert_eq!(found("open /etc/hosts ./run.sh ~/x/ src/a.rs:3 and/or 1/2 README.md"), ["/etc/hosts", "./run.sh", "~/x/", "src/a.rs"]);
}

#[test]
fn a_link_that_wraps_is_one_and_is_marked_on_each_row() {
    let l = line(&["go https://exa", "mple.com/long", "er ok"]);
    let found = find(&l, &[], |_, _| String::new(), |_| None);
    assert_eq!(found[0].target, Target::Url("https://example.com/longer".into()));
    assert_eq!(l.cells(&found[0].range), [(10, 3..14), (11, 0..13), (12, 0..2)]);
}

#[test]
fn rules_come_after_the_programs_links_and_before_the_rest() {
    let mut l = line(&["PROJ-12 https://example.com/PROJ-12"]);
    let rules = [Regex::new(r"PROJ-(\d+)").unwrap()];
    let uri = |i: usize, g: &[Option<String>]| format!("swarm-link:{i}:{}", g[1].clone().unwrap());
    let found = find(&l, &rules, uri, |_| None);
    assert_eq!(found[0].target, Target::Link { uri: "swarm-link:0:12".into(), text: "PROJ-12".into() });
    assert_eq!(found[0].target.text(), "PROJ-12");
    l.links.push((0..7, "https://tracker/12".into()));
    let found = find(&l, &rules, uri, |_| None);
    assert_eq!(found[0].target.text(), "https://tracker/12");
}

#[test]
fn no_label_starts_another_and_there_are_enough() {
    for count in [0, 1, 26, 27, 60, 400, 676] {
        let labels = labels(count);
        assert_eq!(labels.len(), count);
        for (i, a) in labels.iter().enumerate() {
            assert!(labels.iter().enumerate().all(|(j, b)| i == j || !b.starts_with(a.as_str())), "{a}");
        }
    }
    assert_eq!(labels(27).iter().filter(|l| l.len() == 1).count(), 25);
    assert_eq!(labels(5000).len(), 676);
}

#[test]
fn typing_a_label_chooses_and_shift_copies() {
    let make = |n: usize| {
        let text: Vec<String> = (0..n).map(|i| format!("https://example.com/{i}")).collect();
        let l = line(&[text.join(" ").as_str()]);
        let found = find(&l, &[], |_, _| String::new(), |_| None);
        Hints::new(vec![(Grid::FullScreen, l, found)]).unwrap()
    };
    // The last one on screen has the first letter.
    let mut few = make(3);
    assert_eq!(few.press('a'), Typed::Chosen { target: Target::Url("https://example.com/2".into()), copy: false });
    assert_eq!(make(3).press('A'), Typed::Chosen { target: Target::Url("https://example.com/2".into()), copy: true });
    assert_eq!(make(3).press('z'), Typed::NoSuchLabel);
    let mut many = make(30);
    let long = many.hints.iter().find(|(l, _)| l.len() == 2).unwrap().clone();
    let letters: Vec<char> = long.0.chars().collect();
    assert_eq!(many.press(letters[0]), Typed::More);
    assert!(many.backspace() && !many.backspace());
    many.press(letters[0]);
    assert_eq!(many.press(letters[1]), Typed::Chosen { target: long.1, copy: false });
    // The same address twice is one label in two places.
    let l = line(&["http://a.b http://a.b"]);
    let found = find(&l, &[], |_, _| String::new(), |_| None);
    let twice = Hints::new(vec![(Grid::Output(1), l, found)]).unwrap();
    assert_eq!((twice.hints.len(), twice.places.len()), (1, 2));
}
