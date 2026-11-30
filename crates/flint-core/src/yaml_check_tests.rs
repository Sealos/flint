use serde_json::json;

use super::{Problem, Severity, check};
use crate::yaml_schema::ObjectSchemas;

const APPS_V1: &str = include_str!("../../flint-e2e/fixtures/openapi/v3/apis/apps/v1.json");

fn apps_v1() -> ObjectSchemas {
    ObjectSchemas::new(serde_json::from_str(APPS_V1).unwrap())
}

const DEPLOYMENT: &str = "\
apiVersion: apps/v1
kind: Deployment
metadata:
  name: web
  namespace: demo
spec:
  replicas: 2
  selector:
    matchLabels:
      app: web
  template:
    metadata:
      labels:
        app: web
    spec:
      containers:
      - name: web
        image: nginx
";

/// (line, start, end, severity) of each problem, lines and columns from 0.
fn spots(problems: &[Problem]) -> Vec<(u32, u32, u32, Severity)> {
    problems
        .iter()
        .map(|p| (p.line, p.start, p.end, p.severity))
        .collect()
}

#[test]
fn a_valid_object_has_no_problems() {
    assert_eq!(check(DEPLOYMENT, Some(&apps_v1())), vec![]);
    assert_eq!(check(DEPLOYMENT, None), vec![]);
}

#[test]
fn a_wrong_type_underlines_the_value() {
    let yaml = DEPLOYMENT.replace("replicas: 2", "replicas: three");
    let problems = check(&yaml, Some(&apps_v1()));
    assert_eq!(spots(&problems), vec![(6, 12, 17, Severity::Warning)]);
    assert_eq!(
        problems[0].message,
        "\"spec.replicas\" must be an integer, not a string"
    );
}

#[test]
fn a_wrong_type_in_a_list_item_underlines_its_value() {
    let yaml = DEPLOYMENT.replace("image: nginx", "image: [nginx]");
    let problems = check(&yaml, Some(&apps_v1()));
    assert_eq!(problems.len(), 1, "{problems:?}");
    // A list as the value: its key is underlined.
    assert_eq!(spots(&problems), vec![(17, 8, 13, Severity::Warning)]);
}

#[test]
fn an_unknown_field_underlines_its_key() {
    let yaml = DEPLOYMENT.replace("  replicas: 2", "  replica: 2");
    let problems = check(&yaml, Some(&apps_v1()));
    assert_eq!(spots(&problems), vec![(6, 2, 9, Severity::Warning)]);
}

#[test]
fn a_missing_field_underlines_its_parent() {
    let yaml = DEPLOYMENT.replace("      - name: web\n", "      - ports: []\n");
    let problems = check(&yaml, Some(&apps_v1()));
    assert_eq!(problems.len(), 1, "{problems:?}");
    // The list item: from its dash's content to the end of the line.
    assert_eq!((problems[0].line, problems[0].start), (16, 8));
    assert!(problems[0].message.contains("\"name\""), "{problems:?}");
}

#[test]
fn a_flow_mapping_is_located_too() {
    let yaml = format!("{DEPLOYMENT}status: {{replicas: three}}\n");
    let problems = check(&yaml, Some(&apps_v1()));
    assert_eq!(spots(&problems), vec![(18, 19, 24, Severity::Warning)]);
}

#[test]
fn a_syntax_error_has_its_line_and_column() {
    let yaml = format!("{DEPLOYMENT}status: {{replicas: 3\n");
    let problems = check(&yaml, Some(&apps_v1()));
    assert_eq!(problems.len(), 1, "{problems:?}");
    assert_eq!(problems[0].severity, Severity::Error);
    assert!(problems[0].line >= 18, "{problems:?}");
    assert!(!problems[0].message.is_empty());
}

#[test]
fn a_bad_indent_is_a_syntax_error() {
    let yaml = DEPLOYMENT.replace("  namespace: demo", " namespace: demo");
    let problems = check(&yaml, None);
    assert_eq!(problems.len(), 1, "{problems:?}");
    assert_eq!(problems[0].severity, Severity::Error);
    assert_eq!(problems[0].line, 4, "{problems:?}");
}

#[test]
fn a_duplicate_key_is_an_error() {
    let yaml = DEPLOYMENT.replace("  namespace: demo", "  namespace: demo\n  name: again");
    let problems = check(&yaml, None);
    assert_eq!(problems.len(), 1, "{problems:?}");
    assert_eq!(problems[0].severity, Severity::Error);
}

#[test]
fn messages_never_quote_a_value() {
    let yaml = "apiVersion: apps/v1\nkind: Deployment\nspec:\n  replicas: s3cr3t\n  selector: {}\n  template: {}\n";
    let problems = check(yaml, Some(&apps_v1()));
    assert!(!problems.is_empty());
    for problem in &problems {
        assert!(!problem.message.contains("s3cr3t"), "{problem:?}");
    }
}

#[test]
fn checking_a_long_object_is_quick() {
    let mut containers = Vec::new();
    for at in 0..40 {
        containers.push(json!({"name": format!("c{at}"), "image": "nginx",
            "env": (0..5).map(|e| json!({"name": format!("E{e}"), "value": "x"})).collect::<Vec<_>>()}));
    }
    let object = json!({"apiVersion": "apps/v1", "kind": "Deployment",
        "metadata": {"name": "web"},
        "spec": {"selector": {}, "template": {"spec": {"containers": containers}}}});
    let yaml = serde_saphyr::to_string(&object).unwrap();
    assert!(yaml.lines().count() > 500);
    let schemas = apps_v1();
    let started = std::time::Instant::now();
    assert_eq!(check(&yaml, Some(&schemas)), vec![]);
    // Generous for a debug build on a loaded machine; it runs off the UI thread.
    assert!(started.elapsed() < std::time::Duration::from_secs(2));
}
