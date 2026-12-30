use super::*;
use std::collections::BTreeMap;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub(super) enum Kind {
    Playback,
    Cable,
    Cable16,
    Other,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RenderIdentity {
    kind: Kind,
    pub(super) stable: Option<String>,
    from_saved_output: bool,
}

impl RenderIdentity {
    #[cfg(test)]
    pub(super) fn cable(&self) -> bool {
        matches!(self.kind, Kind::Cable | Kind::Cable16)
    }
    pub(super) fn playback(&self) -> bool {
        self.kind == Kind::Playback
    }
    pub(super) fn observed(d: &DeviceInfo, stable: Option<String>) -> Self {
        let name = d.name.to_ascii_lowercase();
        let kind = if d.vb_cable {
            if name.starts_with("cable in 16ch") {
                Kind::Cable16
            } else if name.starts_with("cable input") {
                Kind::Cable
            } else {
                Kind::Other
            }
        } else if d.virtual_input {
            Kind::Other
        } else {
            Kind::Playback
        };
        Self {
            kind,
            stable,
            from_saved_output: false,
        }
    }
}

pub(super) type RenderMap = BTreeMap<String, RenderIdentity>;

pub(super) fn inventory() -> Result<RenderMap> {
    let list = crate::cable_evidence::native_active_inventory()?;
    anyhow::ensure!(!list.enumeration_failed, "Incomplete playback inventory");
    let mut map = RenderMap::new();
    for row in list.endpoints.into_iter().filter(|row| row.active) {
        let d = DeviceInfo::from_endpoint(row);
        let stable = endpoint_stable_id(&d.id).ok().flatten();
        map.insert(d.id.clone(), RenderIdentity::observed(&d, stable));
    }
    Ok(map)
}

pub(crate) fn unique_id<'a>(mut ids: impl Iterator<Item = &'a str>) -> Option<&'a str> {
    let id = ids.next()?;
    ids.next().is_none().then_some(id)
}

impl RecoveryState {
    pub(super) fn migrate(&mut self, settings: &crate::settings::Settings) {
        if self.schema_version == Some(2) {
            return;
        }
        self.add_schema();
        self.schema_version = Some(2);
        // Only a previously stored playback pair attests the old playback ID.
        // Old input settings cannot attest which cable variant was used.
        let id = &settings.output_id;
        if self
            .routes
            .iter()
            .any(|r| &r.original_id == id || &r.expected_id == id)
            || self
                .route_write
                .as_ref()
                .is_some_and(|a| a.before.contains(id) || &a.destination == id)
        {
            if let Some(stable) = settings.output_stable_id.as_ref().filter(|s| valid_id(s)) {
                self.render.insert(
                    id.clone(),
                    RenderIdentity {
                        kind: Kind::Playback,
                        stable: Some(stable.clone()),
                        from_saved_output: true,
                    },
                );
            }
        }
    }

    pub(super) fn capture<'a>(&mut self, live: &RenderMap, ids: impl Iterator<Item = &'a String>) {
        self.add_schema();
        self.schema_version = Some(2);
        for id in ids {
            if let Some(row) = live.get(id) {
                self.render.entry(id.clone()).or_insert_with(|| row.clone());
            }
        }
    }

    pub(super) fn resolve(&self, raw: &str, live: &RenderMap) -> Result<String> {
        let saved = self.render.get(raw);
        if let Some(row) = live.get(raw) {
            anyhow::ensure!(
                saved.is_none_or(|s| s.kind == row.kind),
                "Playback endpoint type changed for {raw:?}"
            );
            return Ok(raw.into());
        }
        let saved = saved.context("Missing playback identity")?;
        let stable = saved.stable.as_ref().context("No historical Stable ID")?;
        anyhow::ensure!(saved.kind != Kind::Other, "Unverified endpoint type");
        let id = unique_id(
            live.iter()
                .filter(|(_, r)| r.stable.as_ref() == Some(stable))
                .map(|(id, _)| id.as_str()),
        )
        .context("Missing or ambiguous playback identity")?;
        anyhow::ensure!(
            live[id].kind == saved.kind,
            "Different playback endpoint type"
        );
        Ok(id.into())
    }

    pub(super) fn check_render(&self) -> Result<()> {
        anyhow::ensure!(
            self.schema_version == Some(2) || (self.render.is_empty() && self.bindings.is_empty()),
            "Unversioned playback identity"
        );
        for (id, row) in &self.render {
            anyhow::ensure!(
                valid_id(id)
                    && row.stable.as_deref().is_none_or(valid_id)
                    && (!row.from_saved_output
                        || (row.kind == Kind::Playback && row.stable.is_some())),
                "Invalid render evidence"
            );
        }
        anyhow::ensure!(
            self.bindings
                .iter()
                .all(|(k, v)| valid_id(k) && valid_id(v)),
            "Invalid playback binding"
        );
        Ok(())
    }

    pub(super) fn bound<'a>(&'a self, raw: &'a str) -> &'a str {
        self.bindings.get(raw).map(String::as_str).unwrap_or(raw)
    }
}

pub fn preserve_history(data: &Path) -> Result<()> {
    if let Some(mut state) = validated_recovery_state(data)? {
        if state.schema_version != Some(2)
            && (!state.routes.is_empty() || state.route_write.is_some())
        {
            let settings = crate::settings::Settings::load(data)
                .context("Reading historical playback preference")?;
            state.migrate(&settings);
            state.save(data)?;
        }
    }
    Ok(())
}

pub(super) fn verify_mapping(raw: &str, id: &str, live: &RenderMap) -> Result<()> {
    if raw != id {
        anyhow::ensure!(
            matches!(output_state(raw)?, OutputState::Missing),
            "Previous endpoint is still present"
        );
        let stable = live[id].stable.as_deref().context("Missing Stable ID")?;
        anyhow::ensure!(
            resolve_stable_id(stable)?.as_deref() == Some(id),
            "Stable ID readback failed"
        );
    }
    active_output(id)
}
