//! Configuration: defaults, env precedence and the title template.

use rorch::config::Config;

#[test]
fn title_template_renders_every_placeholder() {
    let cfg = Config {
        title_template: "{agent}·{role}·{role_label}·{task}·{short}·{run}".to_string(),
        ..Config::default()
    };

    let title = cfg.title_for(
        "code-reviewer",
        "reviewer",
        "t1",
        "review the diff",
        "0123456789abcdef",
    );

    assert!(
        title.starts_with("code-reviewer·reviewer·reviewer·t1·review the diff"),
        "{title}"
    );
    assert!(title.ends_with("abcdef"), "{title}");
    assert!(title.chars().count() <= 80, "{title}");
}

#[test]
fn title_template_is_capped_at_eighty_chars() {
    let cfg = Config {
        title_template: "{short}".to_string(),
        ..Config::default()
    };
    let brief = "x".repeat(400);
    assert_eq!(
        cfg.title_for("explore", "researcher", "t1", &brief, "run")
            .chars()
            .count(),
        44
    );
}

#[test]
fn default_round_budget_is_two() {
    // A targeted retry round is cheap; the config default is two verify attempts
    // and `--rounds N` (src/cli.rs) is the per-run override.
    assert_eq!(Config::default().max_rounds, 2);
}

#[test]
fn unknown_role_falls_back_to_explore() {
    let cfg = Config::default();
    assert_eq!(cfg.agent_for("nope"), "explore");
}

#[test]
fn default_agents_exist_in_a_stock_opencode() {
    let cfg = Config::default();
    for role in ["planner", "coder", "tester", "writer"] {
        assert_eq!(
            cfg.agent_for(role),
            "general",
            "{role} must be able to write"
        );
    }
    for role in ["researcher", "reviewer"] {
        assert_eq!(cfg.agent_for(role), "explore", "{role} has no edit tools");
    }
    assert_eq!(cfg.brain_agent, "general");
}

#[test]
fn store_and_bus_live_under_the_same_data_dir() {
    let cfg = Config::default();
    let store = rorch::config::store_path();
    let bus = rorch::config::bus_path();
    assert_eq!(store.file_name().unwrap(), "runs.sqlite");
    assert_eq!(bus.file_name().unwrap(), "bus.sqlite");
    assert_eq!(store.parent(), bus.parent());
    // Default paths never point at the current directory.
    assert!(store.is_absolute());
    assert!(
        cfg.title_template.starts_with("rorch:"),
        "default child session titles must be labelled rorch, got {:?}",
        cfg.title_template
    );
}
