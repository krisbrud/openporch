//! Golden-file tests: each `golden/<case>.input.yaml` renders to
//! `golden/<case>.yaml`. Run with `OPENPORCH_UPDATE_GOLDEN=1` to rewrite them.

use std::path::Path;

use openporch_k8s::{Input, PodPatch, render};
use serde::Deserialize;
use serde_json::Value;

#[derive(Deserialize)]
struct Case {
    app: String,
    env: String,
    workload: String,
    namespace: String,
    #[serde(default)]
    deployment: Option<String>,
    #[serde(default)]
    secret_paths: Vec<Vec<String>>,
    #[serde(default)]
    patches: Vec<Patch>,
    spec: Value,
}

#[derive(Deserialize)]
struct Patch {
    location: String,
    data: Value,
}

#[test]
fn golden_files_are_current() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/golden");
    let update = std::env::var_os("OPENPORCH_UPDATE_GOLDEN").is_some();
    let mut cases = 0;
    for entry in std::fs::read_dir(&dir).unwrap() {
        let path = entry.unwrap().path();
        let name = path.file_name().unwrap().to_str().unwrap().to_owned();
        let Some(case_name) = name.strip_suffix(".input.yaml") else {
            continue;
        };
        cases += 1;
        let case: Case = serde_yaml_ng::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        let patches: Vec<PodPatch> = case
            .patches
            .into_iter()
            .map(|p| PodPatch {
                location: p.location,
                data: p.data,
            })
            .collect();
        let rendered = render(&Input {
            app: &case.app,
            env: &case.env,
            workload: &case.workload,
            namespace: &case.namespace,
            deployment: case.deployment.as_deref(),
            spec: &case.spec,
            secret_paths: &case.secret_paths,
            patches: &patches,
            hash_key: b"golden-key",
        })
        .unwrap_or_else(|e| panic!("{case_name}: {e}"));
        let mut text = String::new();
        for object in &rendered.objects {
            text.push_str("---\n");
            text.push_str(&serde_yaml_ng::to_string(object).unwrap());
        }
        let golden = dir.join(format!("{case_name}.yaml"));
        if update {
            std::fs::write(&golden, &text).unwrap();
        }
        let expected = std::fs::read_to_string(&golden).unwrap_or_default();
        assert!(
            expected == text,
            "{} is stale; rerun with OPENPORCH_UPDATE_GOLDEN=1\n{text}",
            golden.display()
        );
    }
    assert!(cases >= 3, "the golden cases are missing");
}
