#[path = "../contract/rust/adapters.rs"]
mod adapters;
#[path = "../contract/rust/driver.rs"]
mod driver;
#[path = "../contract/rust/pattern.rs"]
mod pattern;
#[path = "../contract/rust/view.rs"]
mod view;

use std::collections::{BTreeSet, HashMap};
use std::env;
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{de::DeserializeOwned, Deserialize, Deserializer};
use serde_json::Value;

use driver::Driver;
use pattern::Events;

type HarnessResult<T> = Result<T, String>;
const TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Case {
    id: String,
    scenario: String,
    speed: f32,
    #[serde(default)]
    persist: bool,
    fake_only: bool,
    #[serde(default)]
    adapters: Option<Value>,
    steps: Vec<Step>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Step {
    call: String,
    #[serde(default)]
    args: Vec<Value>,
    #[serde(default, deserialize_with = "present")]
    expect: Option<Value>,
    events: Option<Events>,
    #[serde(default)]
    save: HashMap<String, String>,
    known_failure: Option<KnownFailure>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct KnownFailure {
    section: String,
    reason: String,
    actual: Value,
}

fn present<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<Value>, D::Error> {
    Value::deserialize(deserializer).map(Some)
}

fn input<T: DeserializeOwned>(value: Value) -> HarnessResult<T> {
    serde_json::from_value(value).map_err(|error| error.to_string())
}

fn fixture_path(fixtures: &Path, relative: &str) -> HarnessResult<PathBuf> {
    let path = Path::new(relative);
    if relative.is_empty()
        || !path
            .components()
            .all(|part| matches!(part, Component::Normal(_)))
    {
        return Err(format!("invalid fixture path {relative:?}"));
    }
    Ok(fixtures.join(path))
}

fn read_json<T: DeserializeOwned>(path: &Path) -> HarnessResult<T> {
    let contents = fs::read(path).map_err(|error| format!("{}: {error}", path.display()))?;
    serde_json::from_slice(&contents).map_err(|error| format!("{}: {error}", path.display()))
}

struct Context<'a> {
    fixtures: &'a Path,
    vars: HashMap<String, Value>,
}

impl Context<'_> {
    fn resolve(&self, value: Value) -> HarnessResult<Value> {
        match value {
            Value::Array(items) => items.into_iter().map(|item| self.resolve(item)).collect(),
            Value::Object(fields) => {
                if let Some(name) = fields.get("$var") {
                    let name = name.as_str().ok_or("$var requires a variable name")?;
                    if fields.len() != 1 {
                        return Err("a $var reference must occupy its own object".into());
                    }
                    return self
                        .vars
                        .get(name)
                        .cloned()
                        .ok_or_else(|| format!("unknown variable {name:?}"));
                }
                if let Some(reference) = fields.get("$fixture") {
                    let reference = reference.as_str().ok_or("$fixture requires a string")?;
                    if fields.len() != 1 {
                        return Err("a $fixture reference must occupy its own object".into());
                    }
                    let (path, pointer) = reference
                        .split_once('#')
                        .ok_or("$fixture must use path#/pointer")?;
                    let value: Value = read_json(&fixture_path(self.fixtures, path)?)?;
                    return value
                        .pointer(pointer)
                        .cloned()
                        .ok_or_else(|| format!("unknown fixture value {reference:?}"));
                }
                fields
                    .into_iter()
                    .map(|(key, value)| self.resolve(value).map(|value| (key, value)))
                    .collect::<HarnessResult<serde_json::Map<_, _>>>()
                    .map(Value::Object)
            }
            value => Ok(value),
        }
    }
}

struct TempDir(PathBuf);

impl TempDir {
    fn create() -> HarnessResult<Self> {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock must be after Unix epoch");
        let dir = env::temp_dir().join(format!(
            "mk-contract-{}-{}",
            std::process::id(),
            now.as_nanos()
        ));
        fs::create_dir(&dir).map_err(|error| format!("{}: {error}", dir.display()))?;
        Ok(Self(dir))
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).expect("remove contract test directory");
    }
}

enum CaseOutcome {
    Passed,
    KnownFailure,
}

async fn run_case(case: Case, fixtures: &Path, speed: f32) -> HarnessResult<CaseOutcome> {
    let mut context = Context {
        fixtures,
        vars: HashMap::new(),
    };
    let directory = TempDir::create()?;
    let mut driver = Driver::new(
        &directory.0,
        fixtures,
        case.scenario,
        case.speed * speed,
        case.persist,
        case.adapters
            .map(|value| context.resolve(value).and_then(input))
            .transpose()?
            .unwrap_or_default(),
    )?;
    if case.steps.is_empty() {
        return Err("case has no steps".into());
    }
    let len = case.steps.len();
    for (index, step) in case.steps.into_iter().enumerate() {
        let label = format!("step {} ({})", index + 1, step.call);
        let run = async {
            let expect = step
                .expect
                .map(|value| context.resolve(value))
                .transpose()?;
            let events = step
                .events
                .map(|mut events| {
                    events.sequence = events
                        .sequence
                        .into_iter()
                        .map(|value| context.resolve(value))
                        .collect::<HarnessResult<_>>()?;
                    pattern::validate_sequence(&events.sequence)?;
                    Ok::<_, String>(events)
                })
                .transpose()?;
            match (&expect, &events) {
                (Some(expect), None) => pattern::validate(expect)?,
                (None, Some(_)) if step.call == "stream.drain" => {}
                _ => return Err("provide expect, or events for stream.drain".into()),
            }
            let known = step
                .known_failure
                .map(|mut known| {
                    if index + 1 != len || known.section.is_empty() || known.reason.is_empty() {
                        return Err(
                            "known_failure must be last and name its contract section and reason"
                                .into(),
                        );
                    }
                    known.actual = context.resolve(known.actual)?;
                    pattern::validate(&known.actual)?;
                    Ok::<_, String>(known)
                })
                .transpose()?;
            let args = context.resolve(Value::Array(step.args))?;
            let actual = tokio::time::timeout(TIMEOUT, driver.call(&step.call, args))
                .await
                .map_err(|_| "timed out waiting for API call")??;
            let (matched, expected) = match (expect, events) {
                (Some(expected), None) => (pattern::matches(&actual, &expected), expected),
                (None, Some(events)) => {
                    let actual = actual.as_array().expect("stream.drain returns an array");
                    let matched = pattern::sequences_match(actual, &events.sequence, &events.mode);
                    (matched, Value::Array(events.sequence))
                }
                _ => unreachable!("checked expectation shape before calling"),
            };
            if matched {
                if let Some(known) = known {
                    return Err(format!(
                        "unexpected pass of known_failure {}: {}; expected known mismatch {}, actual {actual}",
                        known.section, known.reason, known.actual
                    ));
                }
            } else if let Some(known) =
                known.filter(|known| pattern::matches(&actual, &known.actual))
            {
                println!(
                    "known_failure {} {label} ({}) {}: expected {expected}, actual {actual}",
                    case.id, known.section, known.reason
                );
                return Ok(Some(CaseOutcome::KnownFailure));
            } else {
                return Err(format!("expected {expected}, actual {actual}"));
            }

            for (variable, pointer) in step.save {
                let value = actual.pointer(&pointer).ok_or_else(|| {
                    format!("cannot save {variable:?}, absent path {pointer:?} in {actual}")
                })?;
                if context
                    .vars
                    .insert(variable.clone(), value.clone())
                    .is_some()
                {
                    return Err(format!("duplicate variable {variable:?}"));
                }
            }
            Ok(None)
        };
        if let Some(outcome) = run.await.map_err(|error| format!("{label}: {error}"))? {
            return Ok(outcome);
        }
    }
    Ok(CaseOutcome::Passed)
}

#[test]
fn method_failure_serializes_only_status_fields() {
    let status = mkcore::Status {
        code: mk_ports::status::INVALID_ARGUMENT,
        retryable: false,
    };
    let actual = view::result::<()>(Err(mkcore::CoreError::Failure { status }));
    assert_eq!(
        actual,
        serde_json::json!({"error": {"code": 40000, "retryable": false}})
    );
}

#[tokio::test]
async fn contract_cases() -> HarnessResult<()> {
    let api = Path::new(env!("CARGO_MANIFEST_DIR"));
    let cases_dir = env::var_os("MK_CONTRACT_CASES_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| api.join("contract/cases"));
    let mut paths: Vec<_> = fs::read_dir(&cases_dir)
        .map_err(|error| format!("{}: {error}", cases_dir.display()))?
        .map(|entry| entry.map(|entry| entry.path()))
        .collect::<Result<_, _>>()
        .map_err(|error| error.to_string())?;
    paths.retain(|path| {
        path.extension()
            .is_some_and(|extension| extension == "json")
    });
    paths.sort();
    let mut cases = Vec::new();
    let mut seen = BTreeSet::new();
    for path in paths {
        for case in read_json::<Vec<Case>>(&path)? {
            if case.id.is_empty() || !seen.insert(case.id.clone()) {
                return Err(format!(
                    "{}: empty or duplicate case ID {:?}",
                    path.display(),
                    case.id
                ));
            }
            cases.push(case);
        }
    }
    if cases.is_empty() {
        return Err(format!("no cases in {}", cases_dir.display()));
    }

    let speed = match env::var("MK_CONTRACT_SPEED") {
        Ok(value) => {
            let parsed: f32 = value
                .parse()
                .map_err(|_| format!("invalid MK_CONTRACT_SPEED {value:?}"))?;
            if !parsed.is_finite() || parsed <= 0.0 {
                return Err(format!("invalid MK_CONTRACT_SPEED {value:?}"));
            }
            parsed
        }
        Err(env::VarError::NotPresent) => 1.0,
        Err(error) => return Err(format!("MK_CONTRACT_SPEED: {error}")),
    };
    let fixtures = api.join("fixtures");
    let mut failures = Vec::new();
    let mut passed = 0;
    let mut known_failures = 0;
    if cfg!(feature = "real") {
        let total = cases.len();
        cases.retain(|case| !case.fake_only);
        println!("Rust real: {} fake_only excluded", total - cases.len());
    }
    let total = cases.len();
    for case in cases {
        let id = case.id.clone();
        let scope = if case.fake_only {
            "fake_only"
        } else {
            "common"
        };
        match run_case(case, &fixtures, speed).await {
            Ok(CaseOutcome::Passed) => {
                passed += 1;
                println!("ok {id} [{scope}]");
            }
            Ok(CaseOutcome::KnownFailure) => known_failures += 1,
            Err(error) => {
                eprintln!("FAIL {id}: {error}");
                failures.push(id);
            }
        }
    }
    if failures.is_empty() {
        println!("Rust contract cases: {passed} passed, {known_failures} known failures");
        Ok(())
    } else {
        Err(format!(
            "{} of {total} cases failed: {}",
            failures.len(),
            failures.join(", ")
        ))
    }
}
