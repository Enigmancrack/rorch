use rorch::tools;

#[tokio::test]
async fn read_file_is_jailed() {
    let dir = tempfile::tempdir().unwrap();
    let inside = dir.path().join("note.txt");
    std::fs::write(&inside, "a\nb\nc\n").unwrap();
    let roots = vec![dir.path().display().to_string()];
    let text = tools::read_file(inside.to_str().unwrap(), 2, 1, &roots)
        .await
        .unwrap();
    assert!(text.contains("2: b"), "{text}");

    let outside = tempfile::tempdir().unwrap();
    let outside_file = outside.path().join("secret.txt");
    std::fs::write(&outside_file, "no").unwrap();
    let error = tools::read_file(outside_file.to_str().unwrap(), 1, 1, &roots)
        .await
        .unwrap_err();
    assert!(
        error.to_string().contains("outside allowed roots"),
        "{error}"
    );
}

#[tokio::test]
async fn shell_allowlist_blocks_writes_and_pipes() {
    let dir = tempfile::tempdir().unwrap();
    let roots = vec![dir.path().display().to_string()];
    assert!(tools::shell("ls", &roots).await.is_ok());
    assert!(tools::shell("rm -rf /", &roots).await.is_err());
    assert!(tools::shell("ls | wc -l", &roots).await.is_err());
    assert!(tools::shell("git push", &roots).await.is_err());
}

#[tokio::test]
async fn allowlisted_readers_cannot_write_or_execute() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("a.txt"), "hello\n").unwrap();
    let roots = vec![dir.path().display().to_string()];
    let attacks = [
        "find . -delete",
        "find . -name a.txt -exec rm {} ;",
        "find . -name a.txt -okdir rm {} ;",
        "sed -i s/hello/bye/ a.txt",
        "sed --in-place s/hello/bye/ a.txt",
        "sed -n -e w out.txt a.txt",
        "sort -o out.txt a.txt",
        "tree -o out.txt",
        "rg --pre rm hello",
        "awk {print > out.txt} a.txt",
        "git diff --output=out.txt",
        "git -C .. status",
        "/bin/cat a.txt",
        "cat a.txt > out.txt",
        "ls && ls",
    ];
    for attack in attacks {
        let result = tools::shell(attack, &roots).await;
        assert!(result.is_err(), "should be rejected: {attack}");
    }
    assert!(!dir.path().join("out.txt").exists());
    assert_eq!(
        std::fs::read_to_string(dir.path().join("a.txt")).unwrap(),
        "hello\n"
    );
}

#[tokio::test]
async fn shell_paths_outside_roots_are_rejected() {
    let dir = tempfile::tempdir().unwrap();
    let roots = vec![dir.path().display().to_string()];
    assert!(tools::shell("cat /etc/hostname", &roots).await.is_err());
    assert!(
        tools::shell("cat ../../../etc/hostname", &roots)
            .await
            .is_err()
    );
    assert!(tools::shell("head /etc/passwd", &roots).await.is_err());
}

#[tokio::test]
async fn relative_paths_resolve_against_the_shell_root() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("root");
    std::fs::create_dir_all(root.join("sub")).unwrap();
    std::fs::write(dir.path().join("secret.txt"), "nope\n").unwrap();
    std::fs::write(root.join("inside.txt"), "ok\n").unwrap();
    // The allowed root is the nested `root`, so `../secret.txt` leaves the jail
    // even though it is a perfectly valid file on disk.
    let nested = vec![root.display().to_string()];
    for attack in [
        "cat ../secret.txt",
        "cat sub/../../secret.txt",
        "cat ../../../../../../etc/hostname",
    ] {
        assert!(
            tools::shell(attack, &nested).await.is_err(),
            "should be rejected: {attack}"
        );
    }
    let inside = tools::shell("cat inside.txt", &nested).await.unwrap();
    assert!(inside.contains("ok"), "{inside}");
    let dotted = tools::shell("cat sub/../inside.txt", &nested).await;
    assert!(dotted.is_ok(), "{dotted:?}");
}

#[tokio::test]
async fn shell_keeps_quoted_arguments_together() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("a.txt"), "hello world\nbye\n").unwrap();
    let roots = vec![dir.path().display().to_string()];
    let out = tools::shell("grep \"hello world\" a.txt", &roots)
        .await
        .unwrap();
    assert!(out.contains("hello world"), "{out}");
    let error = tools::shell("grep 'hello a.txt", &roots).await.unwrap_err();
    assert!(error.to_string().contains("unterminated quote"), "{error}");
    assert!(tools::shell("ls\nls", &roots).await.is_err());
}

#[tokio::test]
async fn grep_finds_text() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("a.txt"), "hello world\n").unwrap();
    let roots = vec![dir.path().display().to_string()];
    let out = tools::grep("hello", dir.path().to_str().unwrap(), "", &roots)
        .await
        .unwrap();
    assert!(out.contains("hello world"), "{out}");
}

#[tokio::test]
async fn unknown_tool_is_rejected() {
    let error = tools::call_tool("write_file", &serde_json::json!({"path":"/tmp/x"}), &[])
        .await
        .unwrap_err();
    assert!(error.to_string().contains("unknown tool"), "{error}");
}
