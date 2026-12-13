use std::{
    collections::{HashMap, HashSet},
    rc::Rc,
};

use js_runtime::{
    RejectionPolicy, VerifiedModulePayload, VerifiedModuleProvider, set_preview_time,
};
use serde::Deserialize;
use serde_json::Value;

use super::runtime::runtime;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Corpus {
    schema_version: u32,
    cases: Vec<Case>,
}

#[derive(Deserialize)]
struct Case {
    id: String,
    #[serde(flatten)]
    input: Input,
    #[serde(flatten)]
    outcome: Outcome,
    #[serde(default)]
    unhandled: Vec<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
enum Input {
    Script(String),
    Modules(Modules),
    Compile(String),
}

#[derive(Deserialize)]
#[serde(
    tag = "status",
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
enum Outcome {
    Supported {
        expected: Value,
    },
    Unsupported {
        expected: Value,
    },
    KnownDiff {
        ibex_expected: Value,
        v8_expected: Value,
        reason: String,
        owner: String,
    },
}

#[derive(Deserialize)]
struct Modules(HashMap<String, String>);

impl VerifiedModuleProvider for Modules {
    fn resolve(&self, _: &str, specifier: &str) -> Result<String, String> {
        specifier
            .strip_prefix("./")
            .filter(|name| self.0.contains_key(*name))
            .map(str::to_owned)
            .ok_or_else(|| format!("unknown import {specifier}"))
    }

    fn load(&self, name: &str) -> Result<VerifiedModulePayload, String> {
        self.0
            .get(name)
            .map(|source| VerifiedModulePayload::Source(source.as_str().into()))
            .ok_or_else(|| format!("missing module {name}"))
    }
}

fn execute(input: Input, unhandled: &[String]) -> Result<Value, String> {
    let mut rt = runtime();
    rt.with_context(|s| {
        set_preview_time(s, None);
        Ok(())
    })
    .map_err(|e| e.to_string())?;
    match input {
        Input::Compile(source) => {
            return rt
                .with_context(|s| s.eval(&source, "<script>").map(drop))
                .map_or_else(
                    |e| Ok(Value::String(e.message)),
                    |_| Err("unexpected compile success".into()),
                );
        }
        Input::Script(body) => {
            let script = format!("globalThis.result = (function() {{ {body}\n }})();");
            rt.with_context(|s| super::eval(s, &script).map(drop))
                .map_err(|e| e.to_string())?;
        }
        Input::Modules(modules) => {
            let modules = Rc::new(modules);
            rt.set_module_provider(modules.clone());
            rt.load_module("main.mjs", &modules.0["main.mjs"])
                .map_err(|e| e.to_string())?;
        }
    }
    rt.with_context(|s| super::eval(s, "Promise.resolve(globalThis.result).then(v => { globalThis.json = JSON.stringify(v); });").map(drop))
        .map_err(|e| e.to_string())?;
    let jobs = rt.pump_jobs();
    if !jobs.diagnostics.is_empty() {
        return Err(format!("{:?}", jobs.diagnostics));
    }
    let drain = rt
        .drain_rejections(RejectionPolicy::Log)
        .map_err(|e| e.to_string())?;
    if drain.dropped_rejections != 0
        || drain.updates.iter().any(|u| u.handled)
        || drain
            .updates
            .iter()
            .map(|u| &u.diagnostic.message)
            .ne(unhandled)
    {
        return Err(format!("expected unhandled {unhandled:?}, got {drain:?}"));
    }
    let json = rt
        .evaluate_script("globalThis.json")
        .map_err(|e| e.to_string())?;
    serde_json::from_str(&json).map_err(|e| format!("invalid result {json:?}: {e}"))
}

#[test]
fn conformance() {
    let corpus: Corpus = serde_json::from_str(include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../tests/fixtures/ibex-conformance.json"
    )))
    .unwrap();
    assert_eq!(corpus.schema_version, 1);
    assert!(!corpus.cases.is_empty());
    let mut ids = HashSet::new();
    let mut failures = Vec::new();
    for Case {
        id,
        input,
        outcome,
        unhandled,
    } in corpus.cases
    {
        let expected = match outcome {
            Outcome::Supported { expected } | Outcome::Unsupported { expected } => expected,
            Outcome::KnownDiff {
                ibex_expected,
                v8_expected,
                reason,
                owner,
            } => {
                assert!(
                    !reason.trim().is_empty() && !owner.trim().is_empty(),
                    "{id}"
                );
                assert_ne!(ibex_expected, v8_expected, "promote {id} to supported");
                ibex_expected
            }
        };
        match execute(input, &unhandled) {
            Ok(actual) if actual == expected => (),
            Ok(actual) => failures.push(format!("{id}: got {actual}, expected {expected}")),
            Err(error) => failures.push(format!("{id}: {error}")),
        }
        assert!(ids.insert(id), "duplicate conformance case");
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}
