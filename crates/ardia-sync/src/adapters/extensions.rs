use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;
use std::time::Duration;

use ardia_state::ProfileId;
use ardia_state::sync_engine::scope::{Adapter, ApplyRecords, ExtractContext, Extraction};
use ardia_state::sync_engine::{IndexMap, IndexSet, js_json};
use serde_json::{Map, Value, json};

use super::{CycleContext, data_engine};

pub const EXTENSION: &str = "ext:";
pub const EXTENSION_APPROVAL: &str = "ext:v:";
pub const MAX_INTENTS_FILE: u64 = 16_000_000;
pub const INTENTS_UNREADABLE: &str = "sync_extension_intents_unreadable";
pub const RETRY_MS: i64 = 3_600_000;
pub const INTENTS_DOC: &str = "sync-extensions.json";
pub const HELD: &str = "held";
pub const HELD_INC: &str = "held_inc";
pub const HELD_INSTALLS: &str = "sync_extension_held_installs";
pub const HOLD_UNSAVED: &str = "sync_extension_hold_unsaved";

pub fn is_valid_extension_id(id: &str) -> bool {
    id.len() == 32 && id.bytes().all(|b| (b'a'..=b'p').contains(&b))
}

pub fn extension_key(id: &str) -> String {
    format!("{EXTENSION}{id}")
}

pub fn approval_key(id: &str) -> String {
    format!("{EXTENSION_APPROVAL}{id}")
}

fn id_of(key: &str) -> &str {
    key.strip_prefix(EXTENSION_APPROVAL)
        .or_else(|| key.strip_prefix(EXTENSION))
        .unwrap_or(key)
}

fn is_state_key(key: &str) -> bool {
    key.starts_with(EXTENSION) && !key.starts_with(EXTENSION_APPROVAL)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ExtensionState {
    pub on: bool,
    pub inc: bool,
    pub pin: bool,
}

impl ExtensionState {
    fn to_value(self) -> Value {
        json!({ "on": self.on, "inc": self.inc, "pin": self.pin })
    }
}

fn is_removal(v: Option<&Value>) -> bool {
    v.and_then(|v| v.get("removed")) == Some(&Value::Bool(true))
}

fn extension_state(v: Option<&Value>) -> Option<ExtensionState> {
    if is_removal(v) {
        return None;
    }
    let v = v?.as_object()?;
    Some(ExtensionState {
        on: v.get("on")?.as_bool()?,
        inc: v.get("inc")?.as_bool()?,
        pin: v.get("pin")?.as_bool()?,
    })
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct LocalExtension {
    pub id: String,
    pub syncable: bool,
    pub version: Option<String>,
    pub approved: bool,
    pub fingerprint: Option<String>,
    pub user_disabled: bool,
    pub enabled: bool,
    pub incognito: bool,
    pub pinned: bool,
}

impl LocalExtension {
    fn state(&self) -> ExtensionState {
        ExtensionState {
            on: !self.user_disabled,
            inc: self.incognito,
            pin: self.pinned,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct LocalExtensions {
    pub ready: bool,
    pub extensions: Vec<LocalExtension>,
    pub pending: Vec<String>,
    pub settling: Vec<String>,
    pub queued: Vec<String>,
    pub intents: Vec<(String, String)>,
}

fn strings(v: Option<&Value>) -> Vec<String> {
    v.and_then(Value::as_array)
        .map(|l| {
            l.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

pub fn local_extensions(reply: &Value) -> Option<LocalExtensions> {
    let reply = reply.as_object()?;
    let extensions = reply
        .get("extensions")
        .and_then(Value::as_array)
        .map(|list| {
            list.iter()
                .filter_map(|e| {
                    let user_disabled = e
                        .get("userDisabled")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    Some(LocalExtension {
                        id: e.get("id")?.as_str()?.to_owned(),
                        syncable: e.get("syncable").and_then(Value::as_bool).unwrap_or(false),
                        version: e.get("version").and_then(Value::as_str).map(str::to_owned),
                        approved: e.get("approved").and_then(Value::as_bool).unwrap_or(false),
                        fingerprint: e
                            .get("fingerprint")
                            .and_then(Value::as_str)
                            .map(str::to_owned),
                        user_disabled,
                        enabled: e
                            .get("enabled")
                            .and_then(Value::as_bool)
                            .unwrap_or(!user_disabled),
                        incognito: e.get("incognito").and_then(Value::as_bool).unwrap_or(false),
                        pinned: e.get("pinned").and_then(Value::as_bool).unwrap_or(false),
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    let intents = reply
        .get("intents")
        .and_then(Value::as_array)
        .map(|l| {
            l.iter()
                .filter_map(|i| {
                    Some((
                        i.get("id")?.as_str()?.to_owned(),
                        i.get("kind")?.as_str()?.to_owned(),
                    ))
                })
                .collect()
        })
        .unwrap_or_default();
    Some(LocalExtensions {
        ready: reply.get("ready").and_then(Value::as_bool).unwrap_or(false),
        extensions,
        pending: strings(reply.get("pending")),
        settling: strings(reply.get("settling")),
        queued: strings(reply.get("queued")),
        intents,
    })
}

fn same_state(a: ExtensionState, b: ExtensionState) -> bool {
    a == b
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Intent {
    pub kind: String,
    pub g: u64,
}

#[derive(Default)]
pub struct IntentStore {
    loaded: bool,
    in_memory: bool,
    path: Option<PathBuf>,
    generation: u64,
    profiles: BTreeMap<String, BTreeMap<String, Intent>>,
    unreadable: Option<String>,
    needs_flush: bool,
}

fn valid_intent_kind(kind: &str) -> bool {
    matches!(kind, "installed" | "uninstalled" | HELD | HELD_INC)
}

fn valid_non_neg_int(v: &Value) -> Option<u64> {
    if let Some(u) = v.as_u64() {
        return Some(u);
    }
    let f = v.as_f64()?;
    (f.is_finite() && f >= 0.0 && f.fract() == 0.0 && f <= 9_007_199_254_740_991.0)
        .then_some(f as u64)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SaveOutcome {
    Saved,
    FailedVisible,
    FailedHidden,
}

impl IntentStore {
    fn is_unreadable(&self) -> bool {
        self.unreadable.is_some() || (!self.in_memory && self.path.is_none())
    }

    fn load(&mut self, path: Option<PathBuf>) {
        if self.loaded {
            return;
        }
        let Some(path) = path else {
            return;
        };
        self.loaded = true;
        self.path = Some(path.clone());
        let read = crate::store::durable::read_capped(&path, MAX_INTENTS_FILE);
        let saved = match read {
            Ok(None) => return,
            Ok(Some(bytes)) => match serde_json::from_slice::<Value>(&bytes) {
                Ok(saved) => saved,
                Err(problem) => {
                    self.refuse_saves(format!("it isn't a readable document: {problem}"));
                    return;
                }
            },
            Err(problem) => {
                self.refuse_saves(problem.to_string());
                return;
            }
        };
        let Some(obj) = saved.as_object() else {
            self.refuse_saves("the intents document is not an object".to_owned());
            return;
        };
        if let Some(version) = obj.get("version") {
            let Some(v) = valid_non_neg_int(version) else {
                self.refuse_saves("the intents version is invalid".to_owned());
                return;
            };
            if v > 1 {
                self.refuse_saves(format!("unsupported intents version {v}"));
                return;
            }
        }
        let generation = match obj.get("generation") {
            None => 0,
            Some(v) => match valid_non_neg_int(v) {
                Some(g) => g,
                None => {
                    self.refuse_saves("the intents generation is invalid".to_owned());
                    return;
                }
            },
        };
        let Some(profiles_obj) = obj.get("profiles").and_then(Value::as_object) else {
            self.refuse_saves("the intents profiles field is missing or invalid".to_owned());
            return;
        };
        let mut parsed_profiles = BTreeMap::new();
        for (profile, intents) in profiles_obj {
            let Some(intents_obj) = intents.as_object() else {
                self.refuse_saves(format!("profile {profile} intents is not an object"));
                return;
            };
            let mut entries = BTreeMap::new();
            for (id, entry) in intents_obj {
                let Some(entry_obj) = entry.as_object() else {
                    self.refuse_saves(format!("intent entry {id} is not an object"));
                    return;
                };
                let Some(kind) = entry_obj.get("kind").and_then(Value::as_str) else {
                    self.refuse_saves(format!("intent entry {id} is missing kind"));
                    return;
                };
                if !valid_intent_kind(kind) {
                    self.refuse_saves(format!("intent entry {id} has unknown kind"));
                    return;
                }
                let Some(g) = entry_obj.get("g").and_then(valid_non_neg_int) else {
                    self.refuse_saves(format!("intent entry {id} has invalid generation"));
                    return;
                };
                entries.insert(
                    id.clone(),
                    Intent {
                        kind: kind.to_owned(),
                        g,
                    },
                );
            }
            parsed_profiles.insert(profile.clone(), entries);
        }
        self.generation = generation;
        self.profiles = parsed_profiles;
    }

    fn refuse_saves(&mut self, problem: String) {
        log::warn!(
            "[sync] the extension intents file {} can't be read ({problem}), so it is kept as it is and not written this run",
            self.path
                .as_deref()
                .map_or_else(String::new, |path| path.display().to_string())
        );
        ardia_telemetry::counts::add(INTENTS_UNREADABLE, 1);
        self.unreadable = Some(problem);
    }

    fn save(&mut self) -> bool {
        match self.save_outcome(MAX_INTENTS_FILE) {
            SaveOutcome::Saved => {
                self.needs_flush = false;
                true
            }
            SaveOutcome::FailedVisible => {
                self.needs_flush = true;
                false
            }
            SaveOutcome::FailedHidden => false,
        }
    }

    #[cfg(test)]
    fn save_within(&self, cap: u64) -> bool {
        self.save_outcome(cap) == SaveOutcome::Saved
    }

    fn save_outcome(&self, cap: u64) -> SaveOutcome {
        self.save_outcome_with(&crate::store::durable::RealFs, cap)
    }

    fn save_outcome_with(&self, fs: &dyn crate::store::durable::Durable, cap: u64) -> SaveOutcome {
        if self.in_memory && self.path.is_none() {
            return if self.unreadable.is_none() {
                SaveOutcome::Saved
            } else {
                SaveOutcome::FailedHidden
            };
        }
        let Some(path) = &self.path else {
            return SaveOutcome::FailedHidden;
        };
        if self.unreadable.is_some() {
            return SaveOutcome::FailedHidden;
        }
        let profiles: Map<String, Value> = self
            .profiles
            .iter()
            .map(|(p, intents)| {
                (
                    p.clone(),
                    Value::Object(
                        intents
                            .iter()
                            .map(|(id, i)| (id.clone(), json!({ "kind": i.kind, "g": i.g })))
                            .collect(),
                    ),
                )
            })
            .collect();
        let text =
            js_json(&json!({ "generation": self.generation, "profiles": profiles, "version": 1 }));
        if text.len() as u64 > cap {
            log::warn!(
                "[sync] the extension intents would be {} bytes, over the {cap} a start reads back, so they aren't written",
                text.len()
            );
            return SaveOutcome::FailedHidden;
        }
        let Some(dir) = path.parent() else {
            return SaveOutcome::FailedHidden;
        };
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            return SaveOutcome::FailedHidden;
        };
        match crate::store::durable::write_visible(fs, dir, name, text.as_bytes()) {
            Ok(_) => SaveOutcome::Saved,
            Err(failure) if failure.visible => SaveOutcome::FailedVisible,
            Err(_) => SaveOutcome::FailedHidden,
        }
    }

    fn hold_kind(&mut self, profile: &str, id: &str, kind: &str) -> bool {
        self.hold_kind_with(&crate::store::durable::RealFs, profile, id, kind)
    }

    fn hold_kind_with(
        &mut self,
        fs: &dyn crate::store::durable::Durable,
        profile: &str,
        id: &str,
        kind: &str,
    ) -> bool {
        if self.is_unreadable() {
            return false;
        }
        if self
            .profiles
            .get(profile)
            .and_then(|by_id| by_id.get(id))
            .is_some_and(|i| i.kind == kind)
        {
            if !self.needs_flush {
                return true;
            }
            return match self.save_outcome_with(fs, MAX_INTENTS_FILE) {
                SaveOutcome::Saved => {
                    self.needs_flush = false;
                    true
                }
                SaveOutcome::FailedVisible | SaveOutcome::FailedHidden => false,
            };
        }
        let prev_gen = self.generation;
        self.generation += 1;
        let g = self.generation;
        let prev = self.profiles.entry(profile.to_owned()).or_default().insert(
            id.to_owned(),
            Intent {
                kind: kind.to_owned(),
                g,
            },
        );
        match self.save_outcome_with(fs, MAX_INTENTS_FILE) {
            SaveOutcome::Saved => {
                self.needs_flush = false;
                true
            }
            SaveOutcome::FailedVisible => {
                self.needs_flush = true;
                false
            }
            SaveOutcome::FailedHidden => {
                self.generation = prev_gen;
                if let Some(by_id) = self.profiles.get_mut(profile) {
                    if let Some(old) = prev {
                        by_id.insert(id.to_owned(), old);
                    } else {
                        by_id.remove(id);
                    }
                }
                false
            }
        }
    }

    fn hold(&mut self, profile: &str, id: &str) -> bool {
        self.hold_kind(profile, id, HELD)
    }

    fn release_kind(&mut self, profile: &str, id: &str, kind: &str) -> bool {
        self.release_kind_with(&crate::store::durable::RealFs, profile, id, kind)
    }

    fn release_kind_with(
        &mut self,
        fs: &dyn crate::store::durable::Durable,
        profile: &str,
        id: &str,
        kind: &str,
    ) -> bool {
        if self.is_unreadable() {
            return false;
        }
        let prev = self.profiles.get_mut(profile).and_then(|by_id| {
            if by_id.get(id).is_some_and(|i| i.kind == kind) {
                by_id.remove(id)
            } else {
                None
            }
        });
        let Some(prev) = prev else {
            if !self.needs_flush {
                return true;
            }
            return match self.save_outcome_with(fs, MAX_INTENTS_FILE) {
                SaveOutcome::Saved => {
                    self.needs_flush = false;
                    true
                }
                SaveOutcome::FailedVisible | SaveOutcome::FailedHidden => false,
            };
        };
        match self.save_outcome_with(fs, MAX_INTENTS_FILE) {
            SaveOutcome::Saved => {
                self.needs_flush = false;
                true
            }
            SaveOutcome::FailedVisible => {
                self.needs_flush = true;
                false
            }
            SaveOutcome::FailedHidden => {
                self.profiles
                    .entry(profile.to_owned())
                    .or_default()
                    .insert(id.to_owned(), prev);
                false
            }
        }
    }

    pub fn note(&mut self, profile: &str, id: &str, kind: &str) {
        self.generation += 1;
        let g = self.generation;
        self.profiles.entry(profile.to_owned()).or_default().insert(
            id.to_owned(),
            Intent {
                kind: kind.to_owned(),
                g,
            },
        );
        if !self.save() {
            self.needs_flush = true;
        }
    }

    fn of(&self, profile: &str) -> BTreeMap<String, Intent> {
        self.profiles.get(profile).cloned().unwrap_or_default()
    }

    fn settle(&mut self, profile: &str, published: &BTreeMap<String, u64>) {
        let Some(by_id) = self.profiles.get_mut(profile) else {
            return;
        };
        let before = by_id.len();
        by_id.retain(|id, i| published.get(id) != Some(&i.g));
        if by_id.len() != before && !self.save() {
            self.needs_flush = true;
        }
    }
}

#[derive(Default)]
struct Memory {
    tried: HashMap<String, i64>,
    unsettled: HashSet<String>,
    first_sight_ids: HashSet<String>,
}

const INTENTS_SLOT: &str = "extensions:intents";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ApplyOutcome {
    Applied,
    Skipped,
    Failed,
}

pub enum Change {
    Install {
        id: String,
        record: ExtensionState,
    },
    Reconcile {
        id: String,
        on: Option<bool>,
        inc: Option<bool>,
        pin: bool,
        no_enable_on: bool,
        no_enable_inc: bool,
    },
    Cancel {
        id: String,
    },
}

impl Change {
    fn id(&self) -> &str {
        match self {
            Change::Install { id, .. } | Change::Reconcile { id, .. } | Change::Cancel { id } => id,
        }
    }

    fn plan(&self) -> Value {
        match self {
            Change::Cancel { id } => json!({ "id": id, "record": { "removed": true } }),
            Change::Install { id, record } => {
                json!({ "id": id, "record": record.to_value(), "installOnly": true })
            }
            Change::Reconcile {
                id,
                on,
                inc,
                pin,
                no_enable_on,
                no_enable_inc,
            } => {
                let mut record = Map::new();
                if let Some(on) = on {
                    record.insert("on".to_owned(), Value::Bool(*on));
                }
                if let Some(inc) = inc {
                    record.insert("inc".to_owned(), Value::Bool(*inc));
                }
                record.insert("pin".to_owned(), Value::Bool(*pin));
                json!({
                    "id": id,
                    "record": Value::Object(record),
                    "reconcileOnly": true,
                    "noEnableOn": no_enable_on,
                    "noEnableInc": no_enable_inc,
                })
            }
        }
    }
}

pub struct ExtensionsAdapter {
    cx: CycleContext,
    profile: ProfileId,
    engine_profile: String,
    slot: String,
}

pub fn adapter(cx: &CycleContext, profile: &ProfileId) -> Vec<Box<dyn Adapter>> {
    vec![Box::new(ExtensionsAdapter::new(cx, profile))]
}

impl ExtensionsAdapter {
    pub(super) fn new(cx: &CycleContext, profile: &ProfileId) -> Self {
        let engine_profile = cx.host.state().engine_profile(profile);
        ExtensionsAdapter {
            cx: cx.clone(),
            profile: profile.clone(),
            engine_profile,
            slot: format!("extensions:{profile}"),
        }
    }

    fn intents_path(&self) -> Option<PathBuf> {
        if !self.cx.host.has_main() {
            return None;
        }
        self.cx
            .host
            .on_main(Duration::from_secs(5), |c| c.data_dir())
            .flatten()
            .map(|d| d.join(INTENTS_DOC))
    }

    fn with_intents<T>(&self, f: impl FnOnce(&mut IntentStore) -> T) -> T {
        let has_main = self.cx.host.has_main();
        let path = {
            let mut memory = self.cx.memory.lock();
            let store = memory.slot::<IntentStore>(INTENTS_SLOT);
            if !has_main && !store.loaded {
                store.in_memory = true;
                store.loaded = true;
            }
            let loaded = store.loaded;
            drop(memory);
            if loaded {
                None
            } else {
                Some(self.intents_path())
            }
        };
        let mut memory = self.cx.memory.lock();
        let store = memory.slot::<IntentStore>(INTENTS_SLOT);
        if let Some(path) = path {
            store.load(path);
        }
        f(store)
    }

    fn with_memory<T>(&self, f: impl FnOnce(&mut Memory) -> T) -> T {
        f(self.cx.memory.lock().slot::<Memory>(&self.slot))
    }

    pub(super) fn read(&self) -> Option<LocalExtensions> {
        let reply = data_engine::call(
            &self.cx,
            &self.profile,
            "ac_extensions_sync_state",
            json!({}),
        )?;
        let local = local_extensions(&reply)?;
        if !local.intents.is_empty() {
            let profile = self.engine_profile.clone();
            self.with_intents(|store| {
                for (id, kind) in &local.intents {
                    store.note(&profile, id, kind);
                }
            });
        }
        Some(local)
    }

    fn intents_state(&self) -> (BTreeMap<String, Intent>, bool) {
        let profile = self.engine_profile.clone();
        self.with_intents(|store| (store.of(&profile), store.is_unreadable()))
    }

    fn run(&self, change: Change) -> ApplyOutcome {
        let is_install = matches!(change, Change::Install { .. });
        let reply = data_engine::call(
            &self.cx,
            &self.profile,
            "ac_extensions_sync_apply",
            change.plan(),
        );
        let outcome = match reply {
            None => ApplyOutcome::Failed,
            Some(ref value) if is_install => match value.get("state").and_then(Value::as_str) {
                Some("queued") => ApplyOutcome::Applied,
                _ => ApplyOutcome::Skipped,
            },
            Some(_) => ApplyOutcome::Applied,
        };
        let id = change.id().to_owned();
        self.with_memory(|m| {
            if outcome != ApplyOutcome::Failed {
                m.unsettled.remove(&id);
            } else {
                m.unsettled.insert(id);
            }
        });
        outcome
    }

    #[allow(clippy::too_many_arguments)]
    fn reconcile_one(
        &self,
        id: &str,
        record: Option<&Value>,
        local: &LocalExtensions,
        intents: &BTreeMap<String, Intent>,
        joined: bool,
        prior_base: Option<&Value>,
        unreadable: bool,
        held: &dyn Fn() -> bool,
    ) -> bool {
        if held() {
            return false;
        }
        if !is_valid_extension_id(id) {
            return true;
        }
        let e = local.extensions.iter().find(|x| x.id == id);
        let pending = local.pending.iter().any(|p| p == id);
        let queued = local.queued.iter().any(|p| p == id);
        let held_here = intents.get(id).is_some_and(|i| i.kind == HELD);
        let held_inc = intents.get(id).is_some_and(|i| i.kind == HELD_INC);
        if is_removal(record) {
            if intents.get(id).is_some_and(|i| i.kind == "installed") {
                return true;
            }
            if e.is_none() && (pending || queued) {
                let outcome = self.run(Change::Cancel { id: id.to_owned() });
                if outcome == ApplyOutcome::Failed {
                    return false;
                }
                if held_here {
                    let profile = self.engine_profile.clone();
                    if !self.with_intents(|store| store.release_kind(&profile, id, HELD)) {
                        return false;
                    }
                }
                return true;
            }
            if e.is_none() && held_here {
                let profile = self.engine_profile.clone();
                if !self.with_intents(|store| store.release_kind(&profile, id, HELD)) {
                    return false;
                }
            }
            if !held_here && !joined && e.is_some_and(|e| e.syncable) {
                let profile = self.engine_profile.clone();
                self.with_intents(|store| store.note(&profile, id, "installed"));
            }
            return true;
        }
        let Some(record) = extension_state(record) else {
            return true;
        };
        if let Some(e) = e {
            if !e.syncable {
                return true;
            }
            let here = e.state();
            let first_sight = !joined || prior_base.is_none();
            let clamp_on = unreadable || held_here || first_sight;
            let clamp_inc = clamp_on || held_inc;
            let wanted = ExtensionState {
                on: if clamp_on {
                    record.on && here.on
                } else {
                    record.on
                },
                inc: if clamp_inc {
                    record.inc && here.inc
                } else {
                    record.inc
                },
                pin: record.pin,
            };
            if clamp_on && record.on && !here.on {
                let profile = self.engine_profile.clone();
                if !self.with_intents(|store| store.hold_kind(&profile, id, HELD)) {
                    ardia_telemetry::counts::add(HOLD_UNSAVED, 1);
                    return false;
                }
            } else if !held_here && clamp_inc && record.inc && !here.inc {
                let profile = self.engine_profile.clone();
                if !self.with_intents(|store| store.hold_kind(&profile, id, HELD_INC)) {
                    ardia_telemetry::counts::add(HOLD_UNSAVED, 1);
                    return false;
                }
            }
            if !same_state(wanted, here) {
                if held() {
                    return false;
                }
                let omit_on = clamp_on && record.on && !here.on;
                let omit_inc = clamp_inc && record.inc && !here.inc;
                return self.run(Change::Reconcile {
                    id: id.to_owned(),
                    on: (!omit_on).then_some(wanted.on),
                    inc: (!omit_inc).then_some(wanted.inc),
                    pin: wanted.pin,
                    no_enable_on: clamp_on,
                    no_enable_inc: clamp_inc,
                }) != ApplyOutcome::Failed;
            }
            self.with_memory(|m| {
                m.unsettled.remove(id);
            });
            return true;
        }
        if intents.get(id).is_some_and(|i| i.kind == "uninstalled") {
            return true;
        }
        let profile = self.engine_profile.clone();
        if !self.with_intents(|store| store.hold(&profile, id)) {
            ardia_telemetry::counts::add(HOLD_UNSAVED, 1);
            return false;
        }
        if held() {
            return false;
        }
        let outcome = self.run(Change::Install {
            id: id.to_owned(),
            record: arrives_off(record),
        });
        if outcome == ApplyOutcome::Applied {
            ardia_telemetry::counts::add(HELD_INSTALLS, 1);
        }
        outcome != ApplyOutcome::Failed
    }
}

fn arrives_off(record: ExtensionState) -> ExtensionState {
    ExtensionState {
        on: false,
        inc: false,
        pin: record.pin,
    }
}

impl Adapter for ExtensionsAdapter {
    fn prefix(&self) -> &str {
        EXTENSION
    }

    fn adopt_remote_on_join(&self) -> bool {
        true
    }

    fn extract(&mut self, cx: &ExtractContext) -> Option<Extraction> {
        if !data_engine::profile_open(&self.cx, &self.profile) {
            return None;
        }
        let local = self.read().filter(|l| l.ready)?;
        let (intents, unreadable) = self.intents_state();
        let unsettled = self.with_memory(|m| m.unsettled.clone());
        let mut values = IndexMap::new();
        let mut captured: BTreeMap<String, u64> = BTreeMap::new();
        let mut installed = HashSet::new();
        let mut first_sight_insert = HashSet::new();
        let mut first_sight_clear = HashSet::new();
        let settling: HashSet<&String> = local
            .pending
            .iter()
            .chain(local.settling.iter())
            .chain(unsettled.iter())
            .collect();
        for e in &local.extensions {
            if !e.syncable || e.version.as_deref().is_none_or(str::is_empty) {
                continue;
            }
            installed.insert(e.id.clone());
            if settling.contains(&e.id) {
                continue;
            }
            if unreadable && !e.state().on {
                continue;
            }
            let key = extension_key(&e.id);
            let stored = cx.base(&key);
            let base_inc = extension_state(stored.as_ref()).is_some_and(|s| s.inc);
            let mut hold_inc = intents.get(&e.id).is_some_and(|i| i.kind == HELD_INC);
            if intents.get(&e.id).is_some_and(|i| i.kind == HELD) {
                if !e.state().on {
                    continue;
                }
                let profile = self.engine_profile.clone();
                if !e.state().inc && base_inc {
                    if !self.with_intents(|store| store.hold_kind(&profile, &e.id, HELD_INC)) {
                        continue;
                    }
                    hold_inc = true;
                } else {
                    let _ = self.with_intents(|store| store.release_kind(&profile, &e.id, HELD));
                }
            }
            let explicit = intents.get(&e.id).is_some_and(|i| i.kind == "installed");
            if !explicit && ((cx.known(&key) && stored.is_none()) || is_removal(stored.as_ref())) {
                continue;
            }
            if stored.is_none() {
                first_sight_insert.insert(e.id.clone());
            } else if let (Some(current), Some(base_state)) = (
                extension_state(cx.remote(&key)),
                extension_state(stored.as_ref()),
            ) && same_state(current, base_state)
            {
                first_sight_clear.insert(e.id.clone());
            }
            let mut state = e.state();
            if hold_inc {
                if state.inc || !base_inc {
                    let profile = self.engine_profile.clone();
                    let _ =
                        self.with_intents(|store| store.release_kind(&profile, &e.id, HELD_INC));
                } else {
                    state.inc = true;
                }
            } else if unreadable && !state.inc && base_inc {
                state.inc = true;
            }
            values.insert(key, state.to_value());
            if explicit {
                captured.insert(e.id.clone(), intents[&e.id].g);
            }
        }
        if !first_sight_insert.is_empty() || !first_sight_clear.is_empty() {
            self.with_memory(|m| {
                for id in &first_sight_clear {
                    m.first_sight_ids.remove(id);
                }
                m.first_sight_ids.extend(first_sight_insert);
            });
        }
        for (id, intent) in &intents {
            if intent.kind != "uninstalled" || installed.contains(id) {
                continue;
            }
            values.insert(extension_key(id), json!({ "removed": true }));
            captured.insert(id.clone(), intent.g);
        }
        let mine: HashSet<String> = values.keys().cloned().collect();
        let republish_ids: HashSet<String> = captured
            .keys()
            .filter(|id| !cx.queued(&extension_key(id)))
            .cloned()
            .collect();
        let memory = self.cx.memory.clone();
        let profile = self.engine_profile.clone();
        Some(
            Extraction::of(values)
                .ignoring(move |key| !mine.contains(key))
                .republishing(move |key| is_state_key(key) && republish_ids.contains(id_of(key)))
                .on_published(move |keys| {
                    let settled: BTreeMap<String, u64> = keys
                        .iter()
                        .filter(|k| is_state_key(k))
                        .map(|k| id_of(k).to_owned())
                        .filter_map(|id| captured.get(&id).map(|g| (id, *g)))
                        .collect();
                    if !settled.is_empty() {
                        memory
                            .lock()
                            .slot::<IntentStore>(INTENTS_SLOT)
                            .settle(&profile, &settled);
                    }
                }),
        )
    }

    fn apply_waits(&self) -> bool {
        !data_engine::profile_open(&self.cx, &self.profile)
    }

    fn apply(
        &mut self,
        visible: &IndexMap<String, Value>,
        changed: &IndexSet<String>,
        records: &ApplyRecords,
    ) -> bool {
        let Some(local) = self.read().filter(|l| l.ready) else {
            return false;
        };
        let (intents, unreadable) = self.intents_state();
        let held = || records.held();
        let ids: IndexSet<String> = changed
            .iter()
            .filter(|k| is_state_key(k))
            .map(|k| id_of(k).to_owned())
            .collect();
        let first_sight_ids = self.with_memory(|m| m.first_sight_ids.clone());
        let mut ok = true;
        for id in ids {
            let key = extension_key(&id);
            let was_first_sight = first_sight_ids.contains(&id);
            let prior_base = if was_first_sight {
                None
            } else {
                records.base(&key)
            };
            let applied = self.reconcile_one(
                &id,
                visible.get(&key),
                &local,
                &intents,
                records.joined,
                prior_base.as_ref(),
                unreadable,
                &held,
            );
            if applied && was_first_sight {
                self.with_memory(|m| {
                    m.first_sight_ids.remove(&id);
                });
            }
            ok = applied && ok;
        }
        ok && !records.held()
    }
}

pub fn reconcile(cx: &CycleContext, profile: &ProfileId, visible: &IndexMap<String, Value>) {
    if !data_engine::profile_open(cx, profile) {
        return;
    }
    let adapter = ExtensionsAdapter::new(cx, profile);
    let Some(local) = adapter.read().filter(|l| l.ready) else {
        return;
    };
    let (intents, unreadable) = adapter.intents_state();
    let now = ardia_state::store::now_ms();
    let held = || cx.host.quitting();
    for (key, record) in visible {
        if !is_state_key(key) || extension_state(Some(record)).is_none() {
            continue;
        }
        let id = id_of(key).to_owned();
        if !is_valid_extension_id(&id) {
            continue;
        }
        if local.extensions.iter().any(|x| x.id == id) {
            continue;
        }
        if held() {
            return;
        }
        let recent = adapter.with_memory(|m| m.tried.get(&id).is_some_and(|t| now - t < RETRY_MS));
        if local.pending.contains(&id) || recent {
            continue;
        }
        adapter.with_memory(|m| m.tried.insert(id.clone(), now));
        adapter.reconcile_one(
            &id,
            Some(record),
            &local,
            &intents,
            true,
            Some(record),
            unreadable,
            &held,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adapters::data_engine::fake;
    use crate::adapters::tests_support::{MemoryTransport, run_cycle};
    use ardia_state::BrowserState;
    use ardia_state::sync_engine::scope::{ScopeOptions, ScopeState, compact};
    use parking_lot::Mutex;
    use std::sync::Arc;

    type Installed = Arc<Mutex<Vec<Value>>>;
    type Applied = Arc<Mutex<Vec<Value>>>;

    const E1: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const E2: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

    fn serve(engine: &fake::FakeEngine, installed: Installed, applied: Applied) {
        engine.answer(move |name, args| match name {
            "ac_extensions_sync_state" => Some(json!({ "ready": true, "extensions": installed.lock().clone(), "pending": [] })),
            "ac_extensions_sync_apply" => {
                applied.lock().push(args.clone());
                let id = args["id"].as_str()?.to_owned();
                let record = &args["record"];
                let reconcile_only = args["reconcileOnly"].as_bool().unwrap_or(false);
                let install_only = args["installOnly"].as_bool().unwrap_or(false);
                if record.get("removed").is_none() {
                    let mut list = installed.lock();
                    let existing = list.iter().position(|e| e["id"] == id);
                    if reconcile_only && existing.is_none() {
                        return Some(json!({ "state": "absent" }));
                    }
                    if install_only && existing.is_some() {
                        return Some(json!({ "state": "kept" }));
                    }
                    let prev_disabled = existing
                        .map(|idx| list[idx]["userDisabled"].as_bool().unwrap_or(false))
                        .unwrap_or(false);
                    let prev_inc = existing
                        .map(|idx| list[idx]["incognito"].as_bool().unwrap_or(false))
                        .unwrap_or(false);
                    let next_disabled = record
                        .get("on")
                        .and_then(Value::as_bool)
                        .map_or(prev_disabled, |on| !on);
                    let next_inc = record
                        .get("inc")
                        .and_then(Value::as_bool)
                        .unwrap_or(prev_inc);
                    list.retain(|e| e["id"] != id);
                    list.push(json!({ "id": id, "syncable": true, "version": "1.0", "approved": true, "fingerprint": "fp", "userDisabled": next_disabled, "incognito": next_inc, "pinned": record["pin"] }));
                    return Some(json!({ "state": if existing.is_some() { "installed" } else { "queued" } }));
                }
                Some(json!({ "state": "cancelled" }))
            }
            _ => None,
        });
    }

    fn mac(name: &str, installed: Vec<Value>) -> (CycleContext, Installed, Applied) {
        let (cx, engine) = fake::context(BrowserState::default(), name);
        let list: Installed = Arc::new(Mutex::new(installed));
        let applied: Applied = Arc::new(Mutex::new(Vec::new()));
        serve(&engine, list.clone(), applied.clone());
        (cx, list, applied)
    }

    fn joined() -> ScopeState {
        ScopeState {
            joined: true,
            ..ScopeState::default()
        }
    }

    fn joining() -> ScopeState {
        ScopeState {
            await_remote: Some(true),
            ..ScopeState::default()
        }
    }

    fn intent(cx: &CycleContext, id: &str) -> Option<String> {
        cx.memory
            .lock()
            .slot::<IntentStore>(INTENTS_SLOT)
            .of("")
            .get(id)
            .map(|i| i.kind.clone())
    }

    fn installed_on(e: &Value) -> bool {
        !e["userDisabled"].as_bool().unwrap_or(false)
    }

    #[test]
    fn an_extension_installed_on_one_mac_arrives_turned_off_on_the_other_and_a_removal_is_a_live_record()
     {
        let transport = MemoryTransport::default();
        let profile = ProfileId::default_profile();
        let (a, ia, _) = mac(
            "AAAA",
            vec![
                json!({ "id": E1, "syncable": true, "version": "1.0", "approved": true, "fingerprint": "fp", "pinned": true }),
            ],
        );
        let (b, ib, applied_b) = mac("BBBB", Vec::new());
        let (mut sa, mut sb) = (joined(), joined());
        let key = extension_key(E1);
        run_cycle(&transport, "p:x", &mut sa, "AAAA", adapter(&a, &profile));
        assert_eq!(
            sa.records[&key].v,
            json!({ "on": true, "inc": false, "pin": true })
        );
        assert!(
            !sa.records.contains_key(&approval_key(E1)),
            "no approval is published"
        );
        run_cycle(&transport, "p:x", &mut sb, "BBBB", adapter(&b, &profile));
        assert_eq!(
            applied_b.lock()[0],
            json!({ "id": E1, "record": { "on": false, "inc": false, "pin": true }, "installOnly": true })
        );
        assert_eq!(intent(&b, E1).as_deref(), Some(HELD));
        run_cycle(&transport, "p:x", &mut sb, "BBBB", adapter(&b, &profile));
        assert_eq!(
            sb.records[&key].v,
            json!({ "on": true, "inc": false, "pin": true }),
            "the held copy's off state is never published over the record"
        );
        ib.lock()[0]["userDisabled"] = json!(false);
        run_cycle(&transport, "p:x", &mut sb, "BBBB", adapter(&b, &profile));
        assert_eq!(intent(&b, E1), None, "turning it on here ends the hold");
        ia.lock()[0]["userDisabled"] = json!(true);
        run_cycle(&transport, "p:x", &mut sa, "AAAA", adapter(&a, &profile));
        run_cycle(&transport, "p:x", &mut sb, "BBBB", adapter(&b, &profile));
        assert!(
            !installed_on(&ib.lock()[0]),
            "once confirmed here, its state follows"
        );
        assert_eq!(
            applied_b.lock().last().unwrap()["reconcileOnly"],
            json!(true)
        );
        ia.lock()[0]["userDisabled"] = json!(false);
        run_cycle(&transport, "p:x", &mut sa, "AAAA", adapter(&a, &profile));
        run_cycle(&transport, "p:x", &mut sb, "BBBB", adapter(&b, &profile));
        assert!(installed_on(&ib.lock()[0]));
        ia.lock().clear();
        a.memory
            .lock()
            .slot::<IntentStore>(INTENTS_SLOT)
            .note("", E1, "uninstalled");
        run_cycle(&transport, "p:x", &mut sa, "AAAA", adapter(&a, &profile));
        assert_eq!(sa.records[&key].v, json!({ "removed": true }));
        let applied = applied_b.lock().len();
        run_cycle(&transport, "p:x", &mut sb, "BBBB", adapter(&b, &profile));
        assert_eq!(ib.lock().len(), 1, "sync never uninstalls");
        assert_eq!(applied_b.lock().len(), applied);
    }

    #[test]
    fn an_older_snapshot_served_to_a_joining_mac_never_turns_a_removed_extension_on() {
        let transport = MemoryTransport::default();
        let profile = ProfileId::default_profile();
        let key = extension_key(E1);
        let approval = approval_key(E1);
        let (a, ia, _) = mac(
            "AAAA",
            vec![
                json!({ "id": E1, "syncable": true, "version": "1.0", "approved": true, "fingerprint": "fp", "incognito": true }),
            ],
        );
        let mut sa = joined();
        run_cycle(&transport, "p:x", &mut sa, "AAAA", adapter(&a, &profile));
        transport.inject(
            "p:x",
            "OLD0",
            vec![(approval.as_str(), json!({ "v": "1.0", "fps": ["fp"] }))],
        );
        run_cycle(&transport, "p:x", &mut sa, "AAAA", adapter(&a, &profile));
        assert!(
            compact(
                &mut sa,
                &transport,
                "p:x",
                "AAAA",
                ardia_state::store::now_ms(),
                &mut ScopeOptions::default(),
                true
            )
            .unwrap()
        );
        let replayed = transport.copy();
        ia.lock().clear();
        a.memory
            .lock()
            .slot::<IntentStore>(INTENTS_SLOT)
            .note("", E1, "uninstalled");
        run_cycle(&transport, "p:x", &mut sa, "AAAA", adapter(&a, &profile));
        assert_eq!(sa.records[&key].v, json!({ "removed": true }));

        let (b, ib, applied_b) = mac("BBBB", Vec::new());
        let mut sb = joining();
        for _ in 0..3 {
            run_cycle(&replayed, "p:x", &mut sb, "BBBB", adapter(&b, &profile));
            reconcile(&b, &profile, &sb.visible(EXTENSION));
        }
        let applied = applied_b.lock().clone();
        assert_eq!(
            applied,
            vec![
                json!({ "id": E1, "record": { "on": false, "inc": false, "pin": false }, "installOnly": true })
            ],
            "it arrives turned off, out of private windows and with no grant"
        );
        assert!(!installed_on(&ib.lock()[0]));
        assert!(
            replayed
                .all_ops()
                .iter()
                .filter(|(k, _)| k == &key)
                .all(|(_, v)| v == &json!({ "on": true, "inc": true, "pin": false })),
            "nothing of the held copy is published"
        );
    }

    #[test]
    fn a_joining_mac_never_turns_on_or_echoes_off_an_extension_it_has_turned_off_or_out_of_incognito()
     {
        let transport = MemoryTransport::default();
        let profile = ProfileId::default_profile();
        let (a, ia, _) = mac(
            "AAAA",
            vec![
                json!({ "id": E1, "syncable": true, "version": "1.0", "approved": true, "fingerprint": "fp", "incognito": true }),
                json!({ "id": E2, "syncable": true, "version": "1.0", "approved": true, "fingerprint": "fp", "incognito": true }),
            ],
        );
        let mut sa = joined();
        run_cycle(&transport, "p:x", &mut sa, "AAAA", adapter(&a, &profile));
        let (b, ib, applied_b) = mac(
            "BBBB",
            vec![
                json!({ "id": E1, "syncable": true, "version": "1.0", "approved": false, "fingerprint": "fp", "userDisabled": true, "pinned": false }),
                json!({ "id": E2, "syncable": true, "version": "1.0", "approved": true, "fingerprint": "fp", "userDisabled": false, "incognito": false, "pinned": false }),
            ],
        );
        let mut sb = joining();
        run_cycle(&transport, "p:x", &mut sb, "BBBB", adapter(&b, &profile));
        reconcile(&b, &profile, &sb.visible(EXTENSION));
        assert!(applied_b.lock().is_empty(), "{:?}", applied_b.lock());
        assert!(!installed_on(&ib.lock()[0]));
        assert!(!ib.lock()[1]["incognito"].as_bool().unwrap());
        assert_eq!(intent(&b, E1).as_deref(), Some(HELD));
        assert_eq!(intent(&b, E2).as_deref(), Some(HELD_INC));
        run_cycle(&transport, "p:x", &mut sb, "BBBB", adapter(&b, &profile));
        run_cycle(&transport, "p:x", &mut sa, "AAAA", adapter(&a, &profile));
        assert!(installed_on(&ia.lock()[0]), "B must not disable A");
        assert!(
            ia.lock()[1]["incognito"].as_bool().unwrap(),
            "B must not disable A's incognito"
        );
    }

    #[test]
    fn first_sight_after_join_and_approval_only_keys_never_turn_on_a_disabled_copy() {
        let transport = MemoryTransport::default();
        let profile = ProfileId::default_profile();
        let key = extension_key(E1);
        transport.inject_at(
            "p:x",
            "ZZZZ",
            ardia_state::store::now_ms() + 60_000,
            vec![(
                key.as_str(),
                json!({ "on": true, "inc": true, "pin": false }),
            )],
        );
        let (b, ib, applied_b) = mac(
            "BBBB",
            vec![
                json!({ "id": E1, "syncable": true, "version": "1.0", "approved": false, "fingerprint": "fp", "userDisabled": true, "pinned": false }),
            ],
        );
        let mut sb = joined();
        run_cycle(&transport, "p:x", &mut sb, "BBBB", adapter(&b, &profile));
        assert!(applied_b.lock().is_empty(), "{:?}", applied_b.lock());
        assert!(!installed_on(&ib.lock()[0]));
        assert_eq!(intent(&b, E1).as_deref(), Some(HELD));
        let approval = approval_key(E1);
        transport.inject(
            "p:x",
            "OLD0",
            vec![(approval.as_str(), json!({ "v": "1.0", "fps": ["fp"] }))],
        );
        run_cycle(&transport, "p:x", &mut sb, "BBBB", adapter(&b, &profile));
        assert!(applied_b.lock().is_empty());
    }

    #[test]
    fn malformed_extension_id_does_not_persist_a_hold_or_block_apply() {
        let transport = MemoryTransport::default();
        let profile = ProfileId::default_profile();
        transport.inject(
            "p:x",
            "AAAA",
            vec![
                (
                    "ext:not-valid-id",
                    json!({ "on": true, "inc": false, "pin": false }),
                ),
                (
                    &extension_key(E1),
                    json!({ "on": true, "inc": false, "pin": true }),
                ),
            ],
        );
        let (b, _, applied_b) = mac("BBBB", Vec::new());
        let mut sb = joined();
        run_cycle(&transport, "p:x", &mut sb, "BBBB", adapter(&b, &profile));
        assert_eq!(intent(&b, "not-valid-id"), None);
        assert_eq!(intent(&b, E1).as_deref(), Some(HELD));
        assert_eq!(applied_b.lock().len(), 1);
        assert_eq!(applied_b.lock()[0]["id"], json!(E1));
    }

    #[test]
    fn unreadable_intents_keeps_existing_disabled_extension_clamped_and_unpublished() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sync-extensions.json");
        std::fs::write(&path, b"{not json").unwrap();
        let transport = MemoryTransport::default();
        let profile = ProfileId::default_profile();
        let (a, ia, _) = mac(
            "AAAA",
            vec![
                json!({ "id": E1, "syncable": true, "version": "1.0", "approved": true, "fingerprint": "fp", "incognito": true }),
            ],
        );
        let mut sa = joined();
        run_cycle(&transport, "p:x", &mut sa, "AAAA", adapter(&a, &profile));
        let (b, ib, applied_b) = mac(
            "BBBB",
            vec![
                json!({ "id": E1, "syncable": true, "version": "1.0", "approved": false, "fingerprint": "fp", "userDisabled": true, "pinned": false }),
            ],
        );
        b.memory
            .lock()
            .slot::<IntentStore>(INTENTS_SLOT)
            .load(Some(path));
        let mut sb = joined();
        run_cycle(&transport, "p:x", &mut sb, "BBBB", adapter(&b, &profile));
        assert!(applied_b.lock().is_empty(), "{:?}", applied_b.lock());
        assert!(!installed_on(&ib.lock()[0]));
        run_cycle(&transport, "p:x", &mut sa, "AAAA", adapter(&a, &profile));
        assert!(installed_on(&ia.lock()[0]));
    }

    #[test]
    fn an_intents_file_that_cant_be_read_is_kept_and_never_overwritten() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sync-extension-intents.json");
        ardia_fs::sparse_files::grow(&std::fs::File::create(&path).unwrap(), 1 << 40).unwrap();
        let mut store = IntentStore::default();
        store.load(Some(path.clone()));
        store.note("p1", E1, "installed");
        assert_eq!(std::fs::metadata(&path).unwrap().len(), 1 << 40);
        assert!(store.unreadable.is_some());
        std::fs::write(&path, b"{not json").unwrap();
        let mut store = IntentStore::default();
        store.load(Some(path.clone()));
        store.note("p1", E1, "installed");
        assert_eq!(std::fs::read(&path).unwrap(), b"{not json");
        assert_eq!(store.of("p1").len(), 1, "the intent still counts in memory");
        std::fs::write(&path, br#"{"version":1,"generation":7}"#).unwrap();
        let mut store = IntentStore::default();
        store.load(Some(path.clone()));
        assert!(store.is_unreadable());
        std::fs::write(
            &path,
            br#"{"version":1,"generation":1,"profiles":{"p1":{"bad":{"kind":"bogus","g":1}}}}"#,
        )
        .unwrap();
        let mut store = IntentStore::default();
        store.load(Some(path));
        assert!(store.is_unreadable());
        assert!(store.of("p1").is_empty());
    }

    #[test]
    fn an_intents_document_over_its_cap_is_never_written() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sync-extension-intents.json");
        let mut store = IntentStore::default();
        store.load(Some(path.clone()));
        store.note("p1", E1, "installed");
        let saved = std::fs::read(&path).unwrap();
        store.generation += 1;
        store.profiles.entry("p1".into()).or_default().insert(
            E2.into(),
            Intent {
                kind: "installed".into(),
                g: store.generation,
            },
        );
        assert!(!store.save_within(16));
        assert_eq!(std::fs::read(&path).unwrap(), saved);
        assert!(store.save_within(MAX_INTENTS_FILE));
        assert_ne!(std::fs::read(&path).unwrap(), saved);
    }

    #[test]
    fn a_failed_hold_or_release_save_does_not_stick_in_memory() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sync-extension-intents.json");
        std::fs::write(&path, b"{not json").unwrap();
        let mut store = IntentStore::default();
        store.load(Some(path));
        assert!(!store.hold("p1", E1));
        assert!(!store.hold("p1", E1));
        assert!(!store.of("p1").contains_key(E1));
        let mut unloaded = IntentStore::default();
        assert!(unloaded.is_unreadable());
        assert!(!unloaded.hold("p1", E1));
        let blocker = dir.path().join("not-a-dir");
        std::fs::write(&blocker, b"file").unwrap();
        let impossible = blocker.join("intents.json");
        let mut store = IntentStore {
            loaded: true,
            path: Some(impossible),
            ..IntentStore::default()
        };
        assert!(!store.hold("p1", E1));
        assert!(!store.hold("p1", E1));
        assert!(!store.of("p1").contains_key(E1));
        store.profiles.entry("p1".into()).or_default().insert(
            E1.into(),
            Intent {
                kind: HELD.into(),
                g: 1,
            },
        );
        assert!(!store.release_kind("p1", E1, HELD));
        assert_eq!(store.of("p1")[E1].kind, HELD);
    }

    #[test]
    fn a_visible_save_failure_retries_before_trusting_the_hold() {
        use std::io;
        use std::path::Path;
        use std::sync::atomic::{AtomicBool, Ordering};

        use crate::store::durable::{Durable, RealFs};

        struct FlakyDirSync {
            fail_dir_sync: AtomicBool,
        }

        impl Durable for FlakyDirSync {
            fn read(&self, path: &Path) -> io::Result<Option<Vec<u8>>> {
                RealFs.read(path)
            }
            fn list(&self, dir: &Path) -> io::Result<Vec<String>> {
                RealFs.list(dir)
            }
            fn exists(&self, path: &Path) -> bool {
                RealFs.exists(path)
            }
            fn create_dir(&self, path: &Path) -> io::Result<()> {
                RealFs.create_dir(path)
            }
            fn write_tmp(&self, path: &Path, bytes: &[u8]) -> io::Result<()> {
                RealFs.write_tmp(path, bytes)
            }
            fn fsync(&self, path: &Path) -> io::Result<()> {
                RealFs.fsync(path)
            }
            fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
                RealFs.rename(from, to)
            }
            fn fsync_dir(&self, dir: &Path) -> io::Result<()> {
                if self.fail_dir_sync.load(Ordering::Relaxed) {
                    return Err(io::Error::other("dir sync failed"));
                }
                RealFs.fsync_dir(dir)
            }
            fn remove(&self, path: &Path) -> io::Result<()> {
                RealFs.remove(path)
            }
            fn remove_dir_all(&self, path: &Path) -> io::Result<()> {
                RealFs.remove_dir_all(path)
            }
            fn lock(&self, path: &Path) -> io::Result<Box<dyn Send + Sync>> {
                RealFs.lock(path)
            }
            fn ubiquitous(&self, dir: &Path) -> bool {
                RealFs.ubiquitous(dir)
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sync-extension-intents.json");
        let fs = FlakyDirSync {
            fail_dir_sync: AtomicBool::new(true),
        };
        let mut store = IntentStore::default();
        store.load(Some(path));
        assert!(!store.hold_kind_with(&fs, "p1", E1, HELD));
        assert_eq!(store.of("p1")[E1].kind, HELD);
        assert!(store.needs_flush);
        assert!(!store.hold_kind_with(&fs, "p1", E1, HELD));
        fs.fail_dir_sync.store(false, Ordering::Relaxed);
        assert!(store.hold_kind_with(&fs, "p1", E1, HELD));
        assert!(!store.needs_flush);

        fs.fail_dir_sync.store(true, Ordering::Relaxed);
        assert!(!store.release_kind_with(&fs, "p1", E1, HELD));
        assert!(!store.of("p1").contains_key(E1));
        assert!(store.needs_flush);
        assert!(!store.release_kind_with(&fs, "p1", E1, HELD));
        fs.fail_dir_sync.store(false, Ordering::Relaxed);
        assert!(store.release_kind_with(&fs, "p1", E1, HELD));
        assert!(!store.needs_flush);
    }
}
