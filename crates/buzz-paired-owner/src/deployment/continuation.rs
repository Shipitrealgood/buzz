//! Reconciliation and continuation use only the existing protected intents.
use super::*;
use buzz_core::host_deployment::{observation, Action, ModelSelection, Outcome};

/// Sanitized current placement evidence. Receipts alone are historical.
#[derive(Serialize)]
pub struct Operation {
    /// Exact operation was found under current read permission.
    pub admitted: bool,
    /// Placement still belongs to this operation's admitted revision.
    pub current: bool,
    /// Relay's current admitted revision, including failed operations.
    pub revision: Option<u64>,
    /// Validated opaque native unit; never an executable path.
    pub unit: Option<String>,
    /// Relay application state, separate from conversational presence.
    pub state: String,
    /// Verified bounded host evidence, absent before a receipt.
    pub body: Option<observation::ResultBody>,
}
impl Device {
    /// Enumerate only this owner's existing bounded journal, validating every row.
    pub fn deployment_intents(&self, selected: &str, keys: &Keys) -> Result<Vec<Intent>> {
        self.deployment_schema()?;
        let mut stmt = self.db.prepare(
            "SELECT data FROM deployment_intents WHERE community=? AND owner=? LIMIT 1025",
        )?;
        let rows = stmt.query_map(params![selected, keys.public_key().to_hex()], |r| {
            r.get::<_, String>(0)
        })?;
        let mut intents = Vec::new();
        for raw in rows {
            let intent: Intent = serde_json::from_str(&raw?)?;
            self.restore_materialization(selected, keys, &intent)?;
            intents.push(intent);
        }
        ensure!(intents.len() <= 1024, "deployment intent capacity exceeded");
        intents.sort_by_key(|i| i.protected.authority.expected_revision);
        Ok(intents)
    }
}
/// Parameters for continuing a deployment with optional effort update.
pub struct ContinueDeploy<'a> {
    pub previous: &'a str,
    pub status: &'a Status,
    pub model: ModelSelection,
    pub effort: Option<Option<String>>,
    pub snapshot: Value,
}

enum Admission {
    Setup(ModelSelection, Option<Option<String>>),
    Start(Command),
}
impl Management {
    /// Reconcile exact journal bytes with the admitted operation and placement.
    pub async fn operation(
        &mut self,
        device: &mut Device,
        signer: &impl Fn() -> Result<Keys>,
        operation: &str,
    ) -> Result<Operation> {
        let keys = signer()?;
        let intent = device
            .deployment_intent(&self.community, &keys, operation)?
            .context("missing intent")?;
        device.restore_materialization(&self.community, &keys, &intent)?;
        let reply = self
            .query(
                signer,
                &wire::Query {
                    v: 1,
                    scope: intent.protected.authority.scope.clone(),
                    view: "operation".into(),
                    nonce: hex::encode(rand::random::<[u8; 32]>()),
                    operation_id: Some(operation.into()),
                },
            )
            .await?;
        let keys = signer()?;
        let evidence = reconcile(&keys, &intent, &reply.data)?;
        if let Some(raw) = reply.data["result"].as_str() {
            device.record_deployment_result(
                &self.community,
                &keys,
                operation,
                &serde_json::from_str(raw)?,
                evidence.current,
            )?;
        }
        if evidence.admitted && intent.phase == 2 {
            device.deployment_advance(&self.community, &keys, operation, 3)?;
        }
        Ok(evidence)
    }
    /// Create a new immutable intent only after exact current-operation reconciliation.
    /// Main supplies a keyless snapshot with only the explicitly selected model changed.
    pub async fn continue_deployment(
        &mut self,
        device: &mut Device,
        signer: &impl Fn() -> Result<Keys>,
        previous: &str,
        status: &Status,
        model: ModelSelection,
        snapshot: Value,
    ) -> Result<Intent> {
        self.continue_intent(
            device,
            signer,
            previous,
            status,
            Admission::Setup(model, None),
            snapshot,
        )
        .await
    }
    /// Create a new immutable intent allowing both model and effort update after Prepare.
    pub async fn continue_deployment_with_effort(
        &mut self,
        device: &mut Device,
        signer: &impl Fn() -> Result<Keys>,
        req: ContinueDeploy<'_>,
    ) -> Result<Intent> {
        self.continue_intent(
            device,
            signer,
            req.previous,
            req.status,
            Admission::Setup(req.model, req.effort),
            req.snapshot,
        )
        .await
    }
    /// Retain an explicit same-identity Start using main's validated current settings.
    pub async fn start_existing_deployment(
        &mut self,
        device: &mut Device,
        signer: &impl Fn() -> Result<Keys>,
        previous: &str,
        status: &Status,
        command: Command,
        mut snapshot: Value,
    ) -> Result<Intent> {
        snapshot["existing_start"] = Value::Bool(true);
        self.continue_intent(
            device,
            signer,
            previous,
            status,
            Admission::Start(command),
            snapshot,
        )
        .await
    }
    async fn continue_intent(
        &mut self,
        device: &mut Device,
        signer: &impl Fn() -> Result<Keys>,
        previous: &str,
        status: &Status,
        admission: Admission,
        snapshot: Value,
    ) -> Result<Intent> {
        let evidence = self.operation(device, signer, previous).await?;
        let keys = signer()?;
        let old = device
            .deployment_intent(&self.community, &keys, previous)?
            .context("missing intent")?;
        let a = &old.protected.authority;
        device.deployment_open(&self.community, &keys, a)?;
        let Command::Deploy { config, identity } =
            wire::restore_command(&keys, a, &old.protected.ciphertext)?
        else {
            bail!("not a setup intent");
        };
        let (model, effort, candidate) = match admission {
            Admission::Setup(model, effort) => (model, effort, None),
            Admission::Start(Command::Deploy {
                config,
                identity: candidate_identity,
            }) => {
                ensure!(
                    candidate_identity == identity,
                    "saved agent identity changed"
                );
                (config.model.clone(), None, Some(config))
            }
            Admission::Start(_) => bail!("Start requires Deploy"),
        };
        let permits_state = |state: &str| {
            matches!(state, "needs-login" | "failed") || (candidate.is_some() && state == "applied")
        };
        let revision = if evidence.admitted {
            ensure!(
                evidence.current,
                "placement conflict; another operation advanced it"
            );
            ensure!(
                permits_state(&evidence.state),
                "operation is unresolved or no longer a setup"
            );
            evidence.revision.context("missing placement revision")?
        } else {
            ensure!(
                old.phase < 3 && old.result.is_none() && now()? >= a.expires_at,
                "operation admission unresolved; retry exact intent"
            );
            ensure!(
                candidate.is_some() || matches!(model, ModelSelection::PendingLogin {}),
                "refresh preparation first"
            );
            if a.expected_revision == 0 {
                0
            } else {
                // An absent expired follow-on does not erase the existing
                // placement. Its predecessor's exact current read must prove
                // the nonzero revision before a replacement can be retained.
                let mut proven_revision = None;
                for prior in device.deployment_intents(&self.community, &keys)? {
                    let p = &prior.protected.authority;
                    if p.scope != a.scope
                        || p.agent != a.agent
                        || p.expected_revision.checked_add(1) != Some(a.expected_revision)
                    {
                        continue;
                    }
                    let read = self.operation(device, signer, &p.operation_id).await?;
                    if !read.admitted {
                        continue;
                    }
                    ensure!(
                        read.current && read.revision == Some(a.expected_revision),
                        "placement conflict; predecessor is no longer current"
                    );
                    ensure!(
                        permits_state(&read.state),
                        "predecessor is unresolved or no longer a setup"
                    );
                    let Command::Deploy {
                        config: mut prior_config,
                        identity: prior_identity,
                    } = wire::restore_command(&keys, p, &prior.protected.ciphertext)?
                    else {
                        bail!("invalid setup predecessor");
                    };
                    prior_config.model = config.model.clone();
                    prior_config.effort = config.effort.clone();
                    ensure!(
                        prior_identity == identity
                            && (candidate.is_some() || prior_config == config),
                        "setup predecessor identity or configuration changed"
                    );
                    proven_revision = read.revision;
                }
                proven_revision.context("current predecessor placement unavailable")?
            }
        };
        let selected_config = candidate.as_deref().unwrap_or(&config);
        status.permits(
            &a.scope,
            &selected_config.catalog_revision,
            &selected_config.runtime_id,
            now()?,
        )?;
        if let (None, ModelSelection::Selected { id }) = (&candidate, &model) {
            let body = evidence
                .body
                .as_ref()
                .context("preparation observation unavailable")?;
            let observation = body.observation.as_ref().context("models unavailable")?;
            observation.current(&body.result, &config, now()?)?;
            ensure!(
                observation.permits_attempt(),
                "current host readiness unavailable"
            );
            let observation::Models::Available { catalog } = &observation.models else {
                bail!("models unavailable");
            };
            ensure!(
                catalog.models.iter().any(|m| &m.id == id),
                "selected model is no longer available"
            );
        }
        // Local expiry/phase cannot prove non-admission after a lost reply.
        // Verify every same-revision expired peer before allowing its retained
        // row to be superseded. No new peer may slip into the transaction.
        let mut absent_peers = Vec::new();
        for peer in device.deployment_intents(&self.community, &keys)? {
            let p = &peer.protected.authority;
            if p.scope == a.scope
                && p.agent == a.agent
                && p.expected_revision == revision
                && p.operation_id != previous
            {
                ensure!(
                    p.expires_at <= now()? && peer.phase < 3 && peer.result.is_none(),
                    "competing retained setup exists"
                );
                let read = self.operation(device, signer, &p.operation_id).await?;
                ensure!(!read.admitted, "competing setup was admitted");
                absent_peers.push(p.operation_id.clone());
            }
        }
        let keys = signer()?;
        let prior = device.restore_materialization(&self.community, &keys, &old)?;
        let mut expected = prior.clone();
        expected["record"]["model"] = match &model {
            ModelSelection::Selected { id } => Value::String(id.clone()),
            ModelSelection::PendingLogin {} => prior["record"]["model"].clone(),
        };
        if let Some(next_effort) = &effort {
            if let Some(e) = next_effort {
                ensure!(
                    !e.is_empty() && e.len() <= 256 && !e.chars().any(char::is_control),
                    "invalid thinking effort"
                );
            }
            expected["record"]["effort"] = match next_effort {
                Some(e) => Value::String(e.clone()),
                None => Value::Null,
            };
        }
        ensure!(
            candidate.is_some() || snapshot == expected,
            "saved setup configuration changed"
        );
        let existing_start = candidate.is_some();
        let mut next_config = *candidate.unwrap_or(config);
        next_config.model = model;
        if let Some(next_effort) = effort {
            next_config.effort = next_effort;
        }
        let authority = Authority {
            v: 1,
            scope: a.scope.clone(),
            agent: a.agent,
            action: Action::Deploy,
            operation_id: hex::encode(rand::random::<[u8; 32]>()),
            expected_revision: revision,
            expires_at: now()? + 600,
            content_sha256: String::new(),
        };
        let command = Command::Deploy {
            config: Box::new(next_config),
            identity,
        };
        device.retain_deployment(
            &self.community,
            &keys,
            Retain {
                authority,
                command: &command,
                status,
                snapshot,
                previous: Some((previous, &absent_peers)),
                existing_start,
            },
        )
    }
}
pub(super) fn reconcile(keys: &Keys, intent: &Intent, data: &Value) -> Result<Operation> {
    let a = &intent.protected.authority;
    if data["event"].is_null() {
        ensure!(
            data["state"] == "missing-or-superseded" && data["result"].is_null(),
            "invalid missing operation response"
        );
        return Ok(Operation {
            admitted: false,
            current: false,
            revision: None,
            unit: None,
            state: "unadmitted".into(),
            body: None,
        });
    }
    ensure!(
        data["event"].as_str() == Some(&intent.event),
        "admitted operation bytes changed"
    );
    let revision = data["revision"]
        .as_u64()
        .context("missing placement revision")?;
    let unit = data["unit_id"].as_str().context("missing unit")?;
    ensure!(buzz_core::host_registry::identifier(unit), "invalid unit");
    let state = data["state"].as_str().context("missing operation state")?;
    ensure!(
        matches!(
            state,
            "pending" | "failed" | "needs-login" | "applied" | "cleanup-pending" | "cleaned"
        ),
        "invalid operation state"
    );
    let body = data["result"]
        .as_str()
        .map(|raw| -> Result<_> {
            Ok(wire::open_result_body(
                keys,
                &serde_json::from_str(raw)?,
                a,
            )?)
        })
        .transpose()?;
    if let Some(body) = &body {
        let expected = match body.result.outcome {
            Outcome::NeedsLogin => "needs-login",
            Outcome::Applied => "applied",
            Outcome::Cleaned => "cleaned",
            Outcome::CleanupPending => "cleanup-pending",
            Outcome::Failed => "failed",
            Outcome::Pending => "pending",
        };
        ensure!(state == expected, "receipt and operation state disagree");
    }
    Ok(Operation {
        admitted: true,
        current: a.expected_revision.checked_add(1) == Some(revision),
        revision: Some(revision),
        unit: Some(unit.into()),
        state: state.into(),
        body,
    })
}
