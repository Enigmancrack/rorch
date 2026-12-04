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
