//! End-to-end tests for the deployment and Search workflows.
//!
//! These tests run against a real Atlas Local Docker image. Set
//! `ATLAS_LOCAL_IMAGE_TAG` to select the image tag under test; it defaults to
//! `latest`.
#![cfg(feature = "e2e-tests")]

use std::{
    process::Command,
    thread,
    time::{Duration, Instant, UNIX_EPOCH},
};

use serde_json::Value;

const IMAGE_TAG_ENV: &str = "ATLAS_LOCAL_IMAGE_TAG";

const DATABASE: &str = "e2e";
const COLLECTION: &str = "e2e";

fn image_tag() -> String {
    std::env::var(IMAGE_TAG_ENV)
        .ok()
        .filter(|tag| !tag.is_empty())
        .unwrap_or_else(|| "latest".to_string())
}

/// Unique per run, so a container left behind by an earlier run cannot collide.
fn deployment_name() -> String {
    let millis = UNIX_EPOCH.elapsed().expect("clock after 1970").as_millis();
    format!("e2e-{millis}")
}

/// Runs the CLI with JSON output, panicking with the CLI's own output on failure.
///
/// Failures such as a rejected index creation are reported as
/// `"outcome": "failed"` with a zero exit code, so callers assert on the outcome
/// rather than on the exit status.
///
/// TODO (CLOUDP-485316): Update failure check once failure returns exit 0 bug is fixed
fn run(args: &[&str]) -> Value {
    let mut full = vec!["-o", "json"];
    full.extend_from_slice(args);
    let output = Command::new(env!("CARGO_BIN_EXE_atlas-local"))
        .args(&full)
        .output()
        .expect("run atlas-local");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success(),
        "`atlas-local {}` failed:\nstdout: {stdout}\nstderr: {}",
        full.join(" "),
        String::from_utf8_lossy(&output.stderr),
    );
    serde_json::from_str(&stdout).unwrap_or_else(|error| {
        panic!(
            "`atlas-local {}` did not print JSON: {error}\n{stdout}",
            full.join(" ")
        )
    })
}

/// Creates the collection the Search index is created on, since a Search index
/// cannot be created on a collection that does not exist.
fn create_collection(port: u16, database: &str, collection: &str) {
    tokio::runtime::Runtime::new()
        .expect("create a tokio runtime")
        .block_on(async {
            let client = mongodb::Client::with_uri_str(format!(
                "mongodb://127.0.0.1:{port}/?directConnection=true"
            ))
            .await
            .expect("connect to the deployment");
            client
                .database(database)
                .create_collection(collection)
                .await
                .expect("create the collection");
        });
}

fn outcome(result: &Value) -> &str {
    result["outcome"]
        .as_str()
        .unwrap_or_else(|| panic!("no outcome in {result}"))
}

fn index_names(result: &Value) -> Vec<&str> {
    result["indexes"]
        .as_array()
        .unwrap_or_else(|| panic!("no indexes in {result}"))
        .iter()
        .map(|index| index["name"].as_str().expect("index should have a name"))
        .collect()
}

fn deployment_names(result: &Value) -> Vec<&str> {
    result
        .as_array()
        .unwrap_or_else(|| panic!("expected a JSON array, got {result}"))
        .iter()
        .map(|deployment| {
            deployment["name"]
                .as_str()
                .expect("deployment should have a name")
        })
        .collect()
}

/// Runs `search indexes list` for the test's database and collection.
fn list_indexes(deployment: &str) -> Value {
    run(&[
        "search",
        "indexes",
        "list",
        "--deploymentName",
        deployment,
        "--db",
        DATABASE,
        "--collection",
        COLLECTION,
    ])
}

/// Deletion is acknowledged before the index stops appearing in `list`, so poll.
fn index_gone(deployment: &str, index: &str) -> bool {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let listed = list_indexes(deployment);
        assert_eq!(
            outcome(&listed),
            "success",
            "listing indexes failed: {listed}"
        );
        if !index_names(&listed).contains(&index) {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        thread::sleep(Duration::from_millis(500));
    }
}

/// Deletes the deployment when it goes out of scope, including on panic.
struct DeploymentGuard {
    name: String,
}

impl Drop for DeploymentGuard {
    fn drop(&mut self) {
        let _ = Command::new(env!("CARGO_BIN_EXE_atlas-local"))
            .args(["-o", "json", "delete", &self.name, "--force"])
            .output();

        // Failures exit 0 (CLOUDP-485316), so verify the deployment is actually gone.
        let still_present = Command::new(env!("CARGO_BIN_EXE_atlas-local"))
            .args(["-o", "json", "list"])
            .output()
            .ok()
            .and_then(|output| serde_json::from_slice::<Value>(&output.stdout).ok())
            .is_some_and(|list| deployment_names(&list).contains(&self.name.as_str()));
        if still_present {
            eprintln!(
                "LEFTOVER: deployment {} was left behind, remove it with `docker rm -f {}`",
                self.name, self.name
            );
        }
    }
}

#[test]
fn deployment_and_search_e2e() {
    let deployment = deployment_name();
    let _guard = DeploymentGuard {
        name: deployment.clone(),
    };
    let index = "e2e-search-index";

    let setup = run(&["setup", &deployment, "--imageTag", &image_tag(), "--force"]);
    assert_eq!(outcome(&setup), "setup", "setup failed: {setup}");
    let port = setup["port"]
        .as_u64()
        .expect("setup should report the deployment port") as u16;
    create_collection(port, DATABASE, COLLECTION);

    let created = run(&[
        "search",
        "indexes",
        "create",
        index,
        "--deploymentName",
        &deployment,
        "--db",
        DATABASE,
        "--collection",
        COLLECTION,
    ]);
    assert_eq!(
        outcome(&created),
        "created",
        "creating index failed: {created}"
    );

    let listed = list_indexes(&deployment);
    assert_eq!(
        outcome(&listed),
        "success",
        "listing indexes failed: {listed}"
    );
    assert!(
        index_names(&listed).contains(&index),
        "expected index {index:?} in {listed}"
    );

    // Creating an index on a collection that does not exist is rejected.
    let rejected = run(&[
        "search",
        "indexes",
        "create",
        index,
        "--deploymentName",
        &deployment,
        "--db",
        DATABASE,
        "--collection",
        "missing",
    ]);
    assert_eq!(
        outcome(&rejected),
        "failed",
        "expected a failed outcome: {rejected}"
    );

    let deleted = run(&[
        "search",
        "indexes",
        "delete",
        index,
        "--deploymentName",
        &deployment,
        "--db",
        DATABASE,
        "--collection",
        COLLECTION,
        "--force",
    ]);
    assert_eq!(
        outcome(&deleted),
        "deleted",
        "deleting index failed: {deleted}"
    );
    assert!(
        index_gone(&deployment, index),
        "expected index {index:?} to be deleted, but it is still listed"
    );

    let deleted = run(&["delete", &deployment, "--force"]);
    assert_eq!(
        outcome(&deleted),
        "deleted",
        "deleting deployment failed: {deleted}"
    );
    let listed = run(&["list"]);
    assert!(
        !deployment_names(&listed).contains(&deployment.as_str()),
        "expected deployment {deployment:?} to be deleted, but it is still listed: {listed}"
    );
}
