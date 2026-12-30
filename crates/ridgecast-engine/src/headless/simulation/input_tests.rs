use super::*;
use crate::simulation::{
    profiles::PacketClass,
    scenario::{CompanionRetry, DirectSettings, Seen},
};
use serde_json::{Value, json};

fn example() -> ScenarioArtifact {
    ScenarioArtifact::example("relay-v1").unwrap()
}

fn verified_json(json: &Value) -> Result<ScenarioArtifact, SimError> {
    let bytes = serde_json::to_vec(json).unwrap();
    ScenarioArtifact::verified(&bytes, &ScenarioArtifact::sha256(&bytes))
}

#[test]
fn simulation_artifact_verifies_exact_bytes_and_size() {
    let artifact = example();
    let bytes = serde_json::to_vec(&artifact).unwrap();
    let sha = ScenarioArtifact::sha256(&bytes);
    let decoded = ScenarioArtifact::verified(&bytes, &sha.to_ascii_uppercase()).unwrap();
    assert_eq!(serde_json::to_vec(&decoded).unwrap(), bytes);

    let mut padded = bytes;
    padded.resize(MAX_ARTIFACT_BYTES as usize, b' ');
    assert_eq!(
        ScenarioArtifact::verified(&padded, &sha).unwrap_err(),
        SimError::InvalidInput("Stale scenario artifact SHA-256")
    );
    let padded_sha = ScenarioArtifact::sha256(&padded);
    assert_eq!(
        ScenarioArtifact::verified(&padded, &padded_sha)
            .unwrap()
            .scenario,
        artifact.scenario
    );
    padded.push(b' ');
    assert_eq!(
        ScenarioArtifact::verified(&padded, &padded_sha).unwrap_err(),
        SimError::InvalidInput("Oversized scenario artifact")
    );
}

#[test]
fn simulation_artifact_rejects_unknown_fields_at_each_level() {
    let input = serde_json::to_value(example()).unwrap();
    for pointer in [
        "",
        "/scenario",
        "/scenario/endpoints/0",
        "/scenario/endpoints/0/radio",
        "/scenario/traffic/0",
        "/scenario/observation",
        "/scenario/limits",
        "/paths/0",
    ] {
        let mut malformed = input.clone();
        malformed.pointer_mut(pointer).unwrap()["unexpected"] = json!(true);
        assert_eq!(
            verified_json(&malformed).unwrap_err(),
            SimError::InvalidInput("Invalid scenario artifact"),
            "accepted unknown field at {pointer}"
        );
    }
}

#[test]
fn simulation_artifact_bounded_arrays_admit_limit_and_reject_next_item() {
    let mut fixture = example();
    fixture.scenario.endpoints[0].initial_seen = vec![Seen::MeshCore { hash: 1 }];
    let data = serde_json::to_value(fixture).unwrap();
    for (pointer, cap) in [
        ("/scenario/endpoints", 64),
        ("/scenario/endpoints/0/initial_seen", 160),
        ("/scenario/traffic", 4096),
        ("/scenario/traffic/0/recipients", 64),
        ("/paths", 4032),
    ] {
        // These are deserialization checks. Semantic validation separately
        // rejects duplicated participants, messages and paths.
        let mut input = data.clone();
        let array = input.pointer_mut(pointer).unwrap().as_array_mut().unwrap();
        array.resize(cap, array[0].clone());
        assert!(verified_json(&input).is_ok(), "rejected limit at {pointer}");
        let array = input.pointer_mut(pointer).unwrap().as_array_mut().unwrap();
        array.push(array[0].clone());
        assert_eq!(
            verified_json(&input).unwrap_err(),
            SimError::InvalidInput("Invalid scenario artifact"),
            "accepted beyond limit at {pointer}"
        );
    }
}

#[test]
fn simulation_artifact_ruleset_two_round_trips_direct_and_background() {
    let token = CancellationToken::new();
    let mut fixture = example();
    fixture.scenario.ruleset = 2;
    let mut background = fixture.scenario.traffic[0].clone();
    background.id = 902;
    background.at_us = 1_400_000;
    background.deadline_us = 1_900_000;
    background.background = true;
    background.recipients.clear();
    let direct = &mut fixture.scenario.traffic[0];
    direct.packet = PacketClass::Direct;
    direct.recipients = vec![102];
    // One-hop contacts use an explicitly empty relay path.
    direct.direct = Some(DirectSettings::MeshCore {
        path: Some(vec![]),
        retry: CompanionRetry::None,
    });
    fixture.scenario.endpoints[1].role = Role::Companion;
    fixture.scenario.traffic.push(background);
    let data = serde_json::to_value(&fixture).unwrap();
    assert_eq!(data["scenario"]["traffic"][1]["background"], true);
    assert_eq!(
        data["scenario"]["traffic"][0]["direct"],
        json!({"mesh_core":{"path":[],"retry":"none"}})
    );
    let loaded = verified_json(&data).unwrap();
    assert_eq!(fixture.scenario, loaded.scenario);

    let batch = SimulationRequest::new(vec![loaded], vec![11], 1000, &token).unwrap();
    let local = batch.run_study(&token).unwrap().remove(0);
    assert_eq!(local.ruleset, 2);
    assert_eq!(local.summary.opportunities, 1);
    assert_eq!(local.summary.required, 1);
    assert_eq!(local.summary.timely, 1);
    assert_eq!(local.summary.confirmed, 1);
    assert_eq!(local.recipients[0].message, 901);
    assert_eq!(local.recipients[0].recipient, 102);
    assert!(local.trace.iter().any(|row| row.message == 902));

    let redacted = local.redacted();
    let result = batch.run(&token).unwrap();
    let run = &result.trials[0].runs[0];
    assert_eq!(run.summary, redacted.summary);
    assert_eq!(run.trace, redacted.trace);
    assert!(run.trace.iter().any(|row| row.message == 2));
    let serialized = serde_json::to_value(result).unwrap();
    assert!(serialized["trials"][0]["runs"][0].get("trace").is_none());
}

#[test]
fn simulation_artifact_rejects_incomplete_or_invalid_path_matrices() {
    let cancel = CancellationToken::new();
    let validate = |input| {
        SimulationRequest::new(vec![input], vec![11], 0, &cancel)
            .err()
            .unwrap()
    };
    let mut missing = example();
    missing.paths.pop();
    assert_eq!(
        validate(missing),
        SimError::InvalidInput(
            "Supply a range for each directional path. Use unknown power for missing predictions."
        )
    );
    let duplicate = example().paths[1];
    for invalid in [
        duplicate,
        ReferencePath::new(101, 101, 1., PowerEvidence::Known(-100.)),
        ReferencePath::new(101, 105, 1., PowerEvidence::Known(-100.)),
        ReferencePath::new(101, 102, -1., PowerEvidence::Known(-100.)),
        ReferencePath::new(101, 102, 21_000_001., PowerEvidence::Known(-100.)),
        ReferencePath::new(101, 102, 1., PowerEvidence::Known(f64::NAN)),
        ReferencePath::new(
            101,
            102,
            1.,
            PowerEvidence::Bounded {
                lower_dbm: -90.,
                upper_dbm: -120.,
            },
        ),
    ] {
        let mut input = example();
        input.paths[0] = invalid;
        assert_eq!(
            validate(input),
            SimError::InvalidInput("Invalid or duplicate directional path"),
            "accepted {invalid:?}"
        );
    }
}

#[test]
fn simulation_study_canonicalizes_input_order_and_uses_requested_seeds() {
    let cancel = CancellationToken::new();
    let mut baseline = example();
    let mut message = baseline.scenario.traffic[0].clone();
    message.id += 1;
    message.at_us = 1_100_000;
    message.deadline_us = 1_999_999;
    baseline.scenario.traffic.push(message);
    let mut reordered = baseline.clone();
    reordered.scenario.seed = u64::MAX;
    reordered.scenario.endpoints.reverse();
    reordered.scenario.traffic.reverse();
    reordered.paths.reverse();
    let seeds = vec![u64::MAX - 1, 0, 12];
    let request =
        SimulationRequest::new(vec![baseline, reordered], seeds.clone(), 200, &cancel).unwrap();
    let batch = request.run(&cancel).unwrap();
    assert_eq!(batch.paired_delta, Some(0.));
    assert_eq!(batch.interval_95, Some([0., 0.]));
    let mut digests = Vec::new();
    for (trial, seed) in batch.trials.iter().zip(seeds) {
        assert_eq!(trial.seed, seed);
        assert_eq!(trial.runs[0], trial.runs[1]);
        assert_eq!(trial.runs[0].summary.opportunities, 2);
        digests.push(trial.runs[0].scenario_digest);
    }
    digests.sort_unstable();
    digests.dedup();
    assert_eq!(digests.len(), batch.trials.len());
    assert_eq!(
        request.run_study(&cancel).unwrap_err(),
        SimError::InvalidInput("Local inspection requires one seed")
    );
}
