//! Exercises the Active reservation through the existing signed socket fixture.
use super::*;
use std::sync::Mutex;

fn command_for(owner: &Keys, previous: &Intent, settings: &LaunchSettings) -> Command {
    let mut command = wire::restore_command(
        owner,
        &previous.protected.authority,
        &previous.protected.ciphertext,
    )
    .unwrap();
    let Command::Deploy { config, .. } = &mut command else {
        panic!("expected Deploy")
    };
    config.model = d::ModelSelection::Selected {
        id: settings.model.clone(),
    };
    config.effort = settings.effort.clone();
    config.system_prompt = settings.instructions.clone();
    command
}

fn applied_read(host: &Keys, intent: &Intent, current: bool) -> Value {
    let a = &intent.protected.authority;
    let revision = a.expected_revision + 1;
    let receipt = wire::result(
        host,
        &d::DeploymentResult {
            request: a.clone(),
            outcome: d::Outcome::Applied,
            applied_revision: Some(revision),
        },
        now().unwrap(),
    )
    .unwrap();
    serde_json::json!({"event": intent.event, "state": "applied", "result": serde_json::to_string(&receipt).unwrap(),
        "revision": if current { revision } else { revision + 1 }, "unit_id": "ef".repeat(32)})
}

pub(super) async fn exercise(
    management: &mut Management,
    responses: &Mutex<Value>,
    sent: &Mutex<Vec<String>>,
    owner: &Keys,
    host: &Keys,
) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("owner.sqlite");
    let mut device = Device::at(&path).unwrap();
    let scope = paired_scope(&mut device, owner, host);
    let c = &scope.community;
    let r = device
        .reserve_agent(
            c,
            owner,
            ReserveAgent {
                scope: &scope,
                runtime_id: "acp/claude",
                name: "Existing agent",
                picture: None,
                config: ReservationConfig {
                    instructions: None,
                    effort: None,
                    parallelism: 1,
                    respond_to: "owner-only".into(),
                    respond_to_allowlist: vec![],
                    channel_add_policy: "owner_only".into(),
                },
            },
        )
        .unwrap();
    let agent = r.agent;
    let oa = buzz_sdk::nip_oa::compute_auth_tag(owner, &agent, "").unwrap();
    let r = device
        .bind_reservation_attestation(c, owner, &agent, serde_json::from_str(&oa).unwrap())
        .unwrap();
    let (status, mut command, authority, snapshot) = reservation_deploy(&r);
    let Command::Deploy { config, .. } = &mut command else {
        panic!("expected Deploy")
    };
    config.model = d::ModelSelection::Selected {
        id: "initial".into(),
    };
    config.effort = Some("high".into());
    let first = device
        .prepare_deployment(c, owner, authority, &command, &status, snapshot.clone())
        .unwrap();
    let draft = LaunchSettings {
        model: "selected".into(),
        effort: None,
        instructions: Some("Only on next Start".into()),
    };
    let original = LaunchSettings {
        model: "initial".into(),
        effort: Some("high".into()),
        instructions: None,
    };
    let signer = || Ok(owner.clone());
    let reserve = |device: &Device| device.reservation(c, owner, &agent).unwrap().unwrap();
    let applied = |device: &Device| device.applied_launch_settings(c, owner, &agent).unwrap();
    let op = &first.protected.authority.operation_id;
    assert!(device
        .save_launch_settings(c, owner, &agent, draft.clone())
        .is_err());
    *responses.lock().unwrap() = applied_read(host, &first, true);
    management
        .operation(&mut device, &signer, op)
        .await
        .unwrap();
    device
        .mark_reservation_active(c, owner, &agent, op, Some(original.effort.clone()))
        .unwrap();
    // Older readers deny unknown fields. Ordinary Create still writes the legacy shape.
    let ciphertext: String = device
        .db
        .query_row(
            "SELECT ciphertext FROM agent_reservations WHERE community=? AND owner=? AND agent=?",
            params![c, owner.public_key().to_hex(), agent.to_hex()],
            |row| row.get(0),
        )
        .unwrap();
    let plain = Zeroizing::new(
        nip44::decrypt(owner.secret_key(), &owner.public_key(), &ciphertext).unwrap(),
    );
    let secret: Value = serde_json::from_str(&plain).unwrap();
    for field in [
        "saved_launch_settings",
        "applied_operation_id",
        "draft_in_flight",
    ] {
        assert!(secret.get(field).is_none(), "{field}");
    }
    assert_eq!(applied(&device), original);
    assert!(device
        .save_launch_settings(c, &Keys::generate(), &agent, draft.clone())
        .is_err());
    assert!(device
        .save_launch_settings("https://another.test", owner, &agent, draft.clone())
        .is_err());
    device
        .save_launch_settings(c, owner, &agent, draft.clone())
        .unwrap();
    assert_eq!(device.deployment_intents(c, owner).unwrap().len(), 1);
    drop(device);
    let mut device = Device::at(&path).unwrap();
    assert_eq!(
        reserve(&device).saved_launch_settings.as_ref(),
        Some(&draft)
    );
    assert_eq!(applied(&device), original);
    let stale = command_for(owner, &first, &original);
    assert!(management
        .start_existing_deployment(&mut device, &signer, op, &status, stale, snapshot.clone())
        .await
        .is_err());
    let started = management
        .start_existing_deployment(
            &mut device,
            &signer,
            op,
            &status,
            command_for(owner, &first, &draft),
            snapshot.clone(),
        )
        .await
        .unwrap();
    let start_id = &started.protected.authority.operation_id;
    assert_eq!(started.protected.authority.agent, agent);
    assert_eq!(started.protected.authority.scope, scope);
    let retained = reserve(&device);
    assert_eq!(retained.state, ReservationState::Active);
    assert_eq!(retained.operation_id.as_ref(), Some(start_id));
    assert_eq!(
        retained.agent_nsec.as_ref().unwrap().as_str(),
        r.agent_nsec.as_ref().unwrap().as_str()
    );
    assert_eq!(applied(&device), original);
    // A later edit must survive even if the old Start gets its receipt after reopening.
    let newer = LaunchSettings {
        model: "later".into(),
        instructions: None,
        effort: Some("low".into()),
    };
    device
        .save_launch_settings(c, owner, &agent, newer.clone())
        .unwrap();
    for phase in 1..=2 {
        device
            .deployment_advance(c, owner, start_id, phase)
            .unwrap();
    }
    drop(device);
    let mut device = Device::at(&path).unwrap();
    *responses.lock().unwrap() = serde_json::json!({"state": "missing-or-superseded"});
    let before = sent.lock().unwrap().len();
    for _ in 0..2 {
        management
            .dispatch(&mut device, &signer, start_id)
            .await
            .unwrap();
    }
    assert_eq!(
        &sent.lock().unwrap()[before..],
        &[started.event.clone(), started.event.clone()]
    );
    let failure = wire::result(
        host,
        &d::DeploymentResult {
            request: started.protected.authority.clone(),
            outcome: d::Outcome::Failed,
            applied_revision: None,
        },
        now().unwrap(),
    )
    .unwrap();
    *responses.lock().unwrap() = serde_json::json!({"event": started.event, "state": "failed", "result": serde_json::to_string(&failure).unwrap(), "revision": 2, "unit_id": "ef".repeat(32)});
    management
        .operation(&mut device, &signer, start_id)
        .await
        .unwrap();
    assert_eq!(applied(&device), original);
    assert_eq!(
        reserve(&device).saved_launch_settings.as_ref(),
        Some(&newer)
    );
    *responses.lock().unwrap() = applied_read(host, &started, true);
    management
        .operation(&mut device, &signer, start_id)
        .await
        .unwrap();
    assert_eq!(applied(&device), draft);
    assert_eq!(
        reserve(&device).saved_launch_settings.as_ref(),
        Some(&newer)
    );

    let next = management
        .start_existing_deployment(
            &mut device,
            &signer,
            start_id,
            &status,
            command_for(owner, &started, &newer),
            snapshot,
        )
        .await
        .unwrap();
    let next_id = &next.protected.authority.operation_id;
    // Bare status and a historical signed receipt cannot consume this draft.
    *responses.lock().unwrap() = serde_json::json!({"event": next.event, "state": "applied", "revision": 3, "unit_id": "ef".repeat(32)});
    management
        .operation(&mut device, &signer, next_id)
        .await
        .unwrap();
    assert_eq!(
        reserve(&device).saved_launch_settings.as_ref(),
        Some(&newer)
    );
    let mut historical = applied_read(host, &next, false);
    *responses.lock().unwrap() = historical.clone();
    management
        .operation(&mut device, &signer, next_id)
        .await
        .unwrap();
    assert_eq!(applied(&device), draft);
    assert_eq!(
        reserve(&device).saved_launch_settings.as_ref(),
        Some(&newer)
    );
    historical["revision"] = 3.into();
    *responses.lock().unwrap() = historical;
    management
        .operation(&mut device, &signer, next_id)
        .await
        .unwrap();
    drop(device);
    let mut device = Device::at(&path).unwrap();
    assert_eq!(applied(&device), newer);
    assert_eq!(reserve(&device).saved_launch_settings, None);
    device.begin_retire_reservation(c, owner, &agent).unwrap();
    assert!(device
        .save_launch_settings(c, owner, &agent, draft)
        .is_err());
}
