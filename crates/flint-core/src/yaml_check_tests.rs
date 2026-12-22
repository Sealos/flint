use std::sync::Arc;

use serde_json::json;

use super::{Problem, ReadFor, Severity, Unchecked, check, check_on_own_thread, check_read};
use crate::yaml_schema::ObjectSchemas;

const APPS_V1: &str = include_str!("../../flint-e2e/fixtures/openapi/v3/apis/apps/v1.json");

fn apps_v1() -> ObjectSchemas {
    ObjectSchemas::new(serde_json::from_str(APPS_V1).unwrap())
}

fn deployment_schema() -> ReadFor {
    ReadFor {
        schemas: Arc::new(apps_v1()),
        api_version: "apps/v1".to_owned(),
        kind: "Deployment".to_owned(),
    }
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

// The text parses: a duplicate key is the deserializer's strictness, and the server decides.
#[test]
fn a_duplicate_key_is_a_warning() {
    let yaml = DEPLOYMENT.replace("  namespace: demo", "  namespace: demo\n  name: again");
    let problems = check(&yaml, None);
    assert_eq!(problems.len(), 1, "{problems:?}");
    assert_eq!(problems[0].severity, Severity::Warning);
    assert_eq!(problems[0].line, 5, "{problems:?}");
    assert!(problems[0].message.contains("already"), "{problems:?}");
    assert!(!problems[0].message.contains("again"), "{problems:?}");
}

// A number as a key (a Service's or ConfigMap's `8080: x`) is what the server takes as a string.
#[test]
fn a_number_as_a_key_is_accepted() {
    let yaml = "apiVersion: v1\nkind: ConfigMap\ndata:\n  8080: x\n  1.5: y\n";
    assert_eq!(check(yaml, None), vec![]);
    // Whatever else the deserializer refuses in text that parses is never an error.
    let yaml = "apiVersion: v1\nkind: ConfigMap\ndata:\n  true: x\n  ~: y\n  [a]: z\n";
    let problems = check(yaml, None);
    assert!(
        problems.iter().all(|p| p.severity == Severity::Warning),
        "{problems:?}"
    );
}

#[test]
fn a_second_document_is_a_warning() {
    let yaml = format!("{DEPLOYMENT}---\nkind: Service\n");
    let problems = check(&yaml, None);
    assert_eq!(problems.len(), 1, "{problems:?}");
    assert_eq!(problems[0].severity, Severity::Warning);
}

// The bar names the first problem: they come earliest first, whatever order the schema finds them.
#[test]
fn schema_problems_come_earliest_first() {
    let yaml = DEPLOYMENT.replace("  replicas: 2", "  zz: 2").replace(
        "        image: nginx",
        "        image: nginx\n        aa: 1",
    );
    let problems = check(&yaml, Some(&apps_v1()));
    let lines: Vec<u32> = problems.iter().map(|p| p.line).collect();
    assert_eq!(lines, vec![6, 18], "{problems:?}");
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

/// Checks `yaml` as the editor does, on the check's own thread and stack (a deeper recursion
/// than it allows aborts the test run), and times it.
async fn bounded(yaml: String) -> (Vec<Problem>, std::time::Duration) {
    let started = std::time::Instant::now();
    let checked = check_on_own_thread(move || yaml, Some(deployment_schema())).await;
    (checked.problems, started.elapsed())
}

/// Generous for a debug build on a loaded machine; ten times that under AddressSanitizer (the
/// leak-sanitizer CI job sets `ASAN_OPTIONS`), which slows the check several-fold. An unbounded
/// alias bomb expands to 10^11 elements, so it overshoots either limit by orders of magnitude.
fn quick() -> std::time::Duration {
    let secs = if std::env::var_os("ASAN_OPTIONS").is_some() {
        30
    } else {
        3
    };
    std::time::Duration::from_secs(secs)
}

// An alias bomb (each alias ten of the one before) stops at the deserializer's budget: a
// warning, quickly, and the schema never sees the expanded object.
#[tokio::test]
async fn an_alias_bomb_stays_bounded() {
    let mut yaml =
        String::from("apiVersion: v1\nkind: ConfigMap\na0: &a0 [x, x, x, x, x, x, x, x, x, x]\n");
    for at in 1..12 {
        let p = at - 1;
        yaml.push_str(&format!(
            "a{at}: &a{at} [*a{p}, *a{p}, *a{p}, *a{p}, *a{p}, *a{p}, *a{p}, *a{p}, *a{p}, *a{p}]\n"
        ));
    }
    let (problems, took) = bounded(yaml).await;
    assert_eq!(problems.len(), 1, "{problems:?}");
    assert_eq!(problems[0].severity, Severity::Warning);
    assert!(took < quick(), "{took:?}");
}

// Deep nesting, in flow and block style: up to the deserializer's depth budget it is checked,
// past it a warning, past the parser's nesting limit an error, and never a recursion per level
// beyond those.
#[tokio::test]
async fn deep_nesting_stays_bounded() {
    for (depth, found) in [(63, 0), (200, 1), (100_000, 1)] {
        let flow = format!("{}{}", "[".repeat(depth), "]".repeat(depth));
        let (problems, took) = bounded(flow).await;
        assert_eq!(problems.len(), found, "{depth}: {problems:?}");
        assert!(took < quick(), "{depth}: {took:?}");
    }
    let block: String = (0..2_000)
        .map(|at| format!("{}a:\n", " ".repeat(at)))
        .collect();
    let (problems, took) = bounded(block).await;
    assert_eq!(problems.len(), 1, "{problems:?}");
    assert_eq!(problems[0].severity, Severity::Error);
    assert!(took < quick(), "{took:?}");
}

// Every check that looked at no fields says why.
#[test]
fn a_check_says_when_fields_were_not_checked() {
    let read = deployment_schema();
    let why = |yaml: &str| check_read(yaml, Some(&read)).unchecked;
    assert_eq!(why(DEPLOYMENT), None);
    assert_eq!(
        check_read(DEPLOYMENT, None).unchecked,
        Some(Unchecked::NoSchema)
    );
    assert_eq!(why("kind: [Deployment"), Some(Unchecked::Unparsed));
    for refused in [
        format!("{DEPLOYMENT}\nkind: Deployment\n"),
        format!("{DEPLOYMENT}\n---\nkind: Deployment\n"),
        "a: &a [x, x, x, x, x, x, x, x, x, x]\nb: &b [*a, *a, *a, *a, *a, *a, *a, *a, *a, *a]\n\
         c: &c [*b, *b, *b, *b, *b, *b, *b, *b, *b, *b]\n\
         d: &d [*c, *c, *c, *c, *c, *c, *c, *c, *c, *c]\n\
         e: &e [*d, *d, *d, *d, *d, *d, *d, *d, *d, *d]\n\
         f: [*e, *e, *e, *e, *e, *e, *e, *e, *e, *e]\n"
            .to_owned(),
    ] {
        assert_eq!(why(&refused), Some(Unchecked::Refused), "{refused}");
    }
    for other in [
        DEPLOYMENT.replace("kind: Deployment", "kind: StatefulSet"),
        DEPLOYMENT.replace("apiVersion: apps/v1", "apiVersion: apps/v2"),
        DEPLOYMENT.replace("kind: Deployment\n", ""),
    ] {
        assert_eq!(why(&other), Some(Unchecked::OtherKind), "{other}");
    }
    let unknown = ReadFor {
        kind: "Gadget".to_owned(),
        ..deployment_schema()
    };
    let yaml = "apiVersion: apps/v1\nkind: Gadget\n";
    assert_eq!(
        check_read(yaml, Some(&unknown)).unchecked,
        Some(Unchecked::UnknownKind)
    );
}
