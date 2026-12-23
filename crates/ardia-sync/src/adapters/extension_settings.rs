use std::collections::{BTreeMap, HashSet};
use std::path::PathBuf;
use std::time::Duration;

use ardia_state::ProfileId;
use ardia_state::sync_engine::scope::{Adapter, ApplyRecords, ExtractContext, Extraction};
use ardia_state::sync_engine::{IndexMap, IndexSet, canonical, js_json};
use serde_json::{Map, Value, json};

use super::extensions::{ExtensionsAdapter, is_valid_extension_id};
use super::{CycleContext, data_engine};

pub const EXTENSION_SETTINGS: &str = "extset:";
pub const MAX_SETTINGS_FILE: u64 = 16_000_000;
pub const SETTINGS_DOC: &str = "sync-extension-settings.json";
pub const MAX_WRITE_ITEMS: usize = 512;
const MARKERS_SLOT: &str = "extension_settings:markers";

pub fn setting_key(id: &str, setting: &str) -> String {
    format!("{EXTENSION_SETTINGS}{id}:{setting}")
}

pub fn parse_key(key: &str) -> Option<(&str, &str)> {
    let rest = key.strip_prefix(EXTENSION_SETTINGS)?;
    let bytes = rest.as_bytes();
    if bytes.len() < 33 || bytes[32] != b':' {
        return None;
    }
    let id = &rest[..32];
    if !is_valid_extension_id(id) {
        return None;
    }
    Some((id, &rest[33..]))
}

fn wrapped(value: &Value) -> Value {
    json!({ "v": value })
}

fn unwrap_setting(value: &Value) -> Option<&Value> {
    let obj = value.as_object()?;
    if obj.len() != 1 {
        return None;
    }
    obj.get("v")
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SaveOutcome {
    Saved,
    FailedVisible,
    FailedHidden,
}

#[derive(Default)]
pub struct MarkerStore {
    loaded: bool,
    in_memory: bool,
    path: Option<PathBuf>,
    profiles: BTreeMap<String, BTreeMap<String, String>>,
    unreadable: Option<String>,
    needs_flush: bool,
}

impl MarkerStore {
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
        let read = crate::store::durable::read_capped(&path, MAX_SETTINGS_FILE);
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
            self.refuse_saves("the extension settings document is not an object".to_owned());
            return;
        };
        if let Some(version) = obj.get("version")
            && version.as_u64() != Some(1)
        {
            self.refuse_saves("the extension settings version is unsupported".to_owned());
            return;
        }
        let Some(profiles_obj) = obj.get("profiles").and_then(Value::as_object) else {
            self.refuse_saves(
                "the extension settings profiles field is missing or invalid".to_owned(),
            );
            return;
        };
        let mut parsed_profiles = BTreeMap::new();
        for (profile, markers) in profiles_obj {
            let Some(markers_obj) = markers.as_object() else {
                self.refuse_saves("a profile entry is not an object".to_owned());
                return;
            };
            let mut entries = BTreeMap::new();
            for (id, installed) in markers_obj {
                let Some(installed) = installed.as_str() else {
                    self.refuse_saves("a marker entry is not a string".to_owned());
                    return;
                };
                entries.insert(id.clone(), installed.to_owned());
            }
            parsed_profiles.insert(profile.clone(), entries);
        }
        self.profiles = parsed_profiles;
    }

    fn refuse_saves(&mut self, problem: String) {
        log::warn!(
            "[sync] the extension settings file {} can't be read ({problem}), so it is kept as it is and not written this run",
            self.path
                .as_deref()
                .map_or_else(String::new, |path| path.display().to_string())
        );
        self.unreadable = Some(problem);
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
            .map(|(p, markers)| {
                (
                    p.clone(),
                    Value::Object(
                        markers
                            .iter()
                            .map(|(id, installed)| (id.clone(), Value::String(installed.clone())))
                            .collect(),
                    ),
                )
            })
            .collect();
        let text = js_json(&json!({ "profiles": profiles, "version": 1 }));
        if text.len() as u64 > cap {
            log::warn!(
                "[sync] the extension settings markers would be {} bytes, over the {cap} a start reads back, so they aren't written",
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

    fn matches(&self, profile: &str, id: &str, installed: Option<&str>) -> bool {
        if self.needs_flush {
            return false;
        }
        let Some(installed) = installed else {
            return false;
        };
        self.profiles
            .get(profile)
            .and_then(|by_id| by_id.get(id))
            .is_some_and(|stored| stored == installed)
    }

    fn adopt(&mut self, profile: &str, id: &str, installed: &str) -> bool {
        self.adopt_with(&crate::store::durable::RealFs, profile, id, installed)
    }

    fn adopt_with(
        &mut self,
        fs: &dyn crate::store::durable::Durable,
        profile: &str,
        id: &str,
        installed: &str,
    ) -> bool {
        if self.is_unreadable() {
            return false;
        }
        let same = self
            .profiles
            .get(profile)
            .and_then(|by_id| by_id.get(id))
            .is_some_and(|stored| stored == installed);
        if same && !self.needs_flush {
            return true;
        }
        self.write_entry_with(fs, profile, id, Some(installed))
    }

    fn forget(&mut self, profile: &str, id: &str) -> bool {
        self.forget_with(&crate::store::durable::RealFs, profile, id)
    }

    fn forget_with(
        &mut self,
        fs: &dyn crate::store::durable::Durable,
        profile: &str,
        id: &str,
    ) -> bool {
        if self.is_unreadable() {
            return false;
        }
        let stored = self
            .profiles
            .get(profile)
            .is_some_and(|by_id| by_id.contains_key(id));
        if !stored && !self.needs_flush {
            return true;
        }
        self.write_entry_with(fs, profile, id, None)
    }

    fn write_entry_with(
        &mut self,
        fs: &dyn crate::store::durable::Durable,
        profile: &str,
        id: &str,
        installed: Option<&str>,
    ) -> bool {
        let prev = match installed {
            Some(installed) => self
                .profiles
                .entry(profile.to_owned())
                .or_default()
                .insert(id.to_owned(), installed.to_owned()),
            None => self
                .profiles
                .get_mut(profile)
                .and_then(|by_id| by_id.remove(id)),
        };
        match self.save_outcome_with(fs, MAX_SETTINGS_FILE) {
            SaveOutcome::Saved => {
                self.needs_flush = false;
                true
            }
            SaveOutcome::FailedVisible => {
                self.needs_flush = true;
                false
            }
            SaveOutcome::FailedHidden => {
                if let Some(by_id) = self.profiles.get_mut(profile) {
                    match prev {
                        Some(old) => {
                            by_id.insert(id.to_owned(), old);
                        }
                        None => {
                            by_id.remove(id);
                        }
                    }
                }
                false
            }
        }
    }
}

pub struct ExtensionSettingsAdapter {
    cx: CycleContext,
    profile: ProfileId,
    engine_profile: String,
}

pub fn adapter(cx: &CycleContext, profile: &ProfileId) -> Vec<Box<dyn Adapter>> {
    vec![Box::new(ExtensionSettingsAdapter::new(cx, profile))]
}

impl ExtensionSettingsAdapter {
    fn new(cx: &CycleContext, profile: &ProfileId) -> Self {
        let engine_profile = cx.host.state().engine_profile(profile);
        ExtensionSettingsAdapter {
            cx: cx.clone(),
            profile: profile.clone(),
            engine_profile,
        }
    }

    fn markers_path(&self) -> Option<PathBuf> {
        if !self.cx.host.has_main() {
            return None;
        }
        self.cx
            .host
            .on_main(Duration::from_secs(5), |c| c.data_dir())
            .flatten()
            .map(|d| d.join(SETTINGS_DOC))
    }

    fn with_markers<T>(&self, f: impl FnOnce(&mut MarkerStore) -> T) -> T {
        let has_main = self.cx.host.has_main();
        let path = {
            let mut memory = self.cx.memory.lock();
            let store = memory.slot::<MarkerStore>(MARKERS_SLOT);
            if !has_main && !store.loaded {
                store.in_memory = true;
                store.loaded = true;
            }
            let loaded = store.loaded;
            drop(memory);
            if loaded {
                None
            } else {
                Some(self.markers_path())
            }
        };
        let mut memory = self.cx.memory.lock();
        let store = memory.slot::<MarkerStore>(MARKERS_SLOT);
        if let Some(path) = path {
            store.load(path);
        }
        f(store)
    }

    fn read_settings(&self, id: &str) -> Option<Value> {
        data_engine::call(
            &self.cx,
            &self.profile,
            "ac_extension_settings_read",
            json!({ "id": id }),
        )
    }

    fn write_settings(
        &self,
        id: &str,
        set: Map<String, Value>,
        remove: Vec<String>,
    ) -> Option<Value> {
        data_engine::call(
            &self.cx,
            &self.profile,
            "ac_extension_settings_write",
            json!({ "id": id, "set": set, "remove": remove }),
        )
    }
}

impl Adapter for ExtensionSettingsAdapter {
    fn prefix(&self) -> &str {
        EXTENSION_SETTINGS
    }

    fn adopt_remote_on_join(&self) -> bool {
        true
    }

    fn extract(&mut self, cx: &ExtractContext) -> Option<Extraction> {
        if !data_engine::profile_open(&self.cx, &self.profile) {
            return None;
        }
        let local = ExtensionsAdapter::new(&self.cx, &self.profile)
            .read()
            .filter(|l| l.ready)?;
        if self.with_markers(|m| m.is_unreadable()) {
            return None;
        }
        let mut values = IndexMap::new();
        let mut normal = HashSet::new();
        let mut publish = HashSet::new();
        let mut published = HashSet::new();
        let mut remote_live: Option<HashSet<String>> = None;
        let profile = self.engine_profile.clone();
        for e in &local.extensions {
            if !e.syncable || !is_valid_extension_id(&e.id) {
                continue;
            }
            let Some(reply) = self.read_settings(&e.id) else {
                continue;
            };
            if reply.get("state").and_then(Value::as_str) != Some("ok") {
                continue;
            }
            let Some(settings) = reply.get("values").and_then(Value::as_object) else {
                continue;
            };
            let installed = reply.get("installed").and_then(Value::as_str);
            if self.with_markers(|m| m.matches(&profile, &e.id, installed)) {
                normal.insert(e.id.clone());
            } else {
                if !e.enabled {
                    continue;
                }
                let Some(installed) = installed else {
                    continue;
                };
                let live = remote_live.get_or_insert_with(|| {
                    cx.state()
                        .records
                        .iter()
                        .filter(|(_, record)| !record.v.is_null())
                        .filter_map(|(key, _)| parse_key(key).map(|(id, _)| id.to_owned()))
                        .collect()
                });
                if live.contains(&e.id) {
                    continue;
                }
                if !self.with_markers(|m| m.adopt(&profile, &e.id, installed)) {
                    continue;
                }
                publish.insert(e.id.clone());
            }
            for (setting, value) in settings {
                let key = setting_key(&e.id, setting);
                if publish.contains(&e.id) {
                    published.insert(key.clone());
                }
                values.insert(key, wrapped(value));
            }
        }
        Some(Extraction::of(values).ignoring(move |key| {
            let Some((id, _)) = parse_key(key) else {
                return true;
            };
            if normal.contains(id) {
                return false;
            }
            !published.contains(key)
        }))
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
        let mut groups: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for key in changed {
            match parse_key(key) {
                Some((id, _)) => groups.entry(id.to_owned()).or_default().push(key.clone()),
                None => records.landed(key),
            }
        }
        if groups.is_empty() {
            return !records.held();
        }
        let defer_all = |groups: &BTreeMap<String, Vec<String>>| {
            for keys in groups.values() {
                for key in keys {
                    records.defer(key);
                }
            }
        };
        if records.held() {
            defer_all(&groups);
            return false;
        }
        let Some(local) = ExtensionsAdapter::new(&self.cx, &self.profile)
            .read()
            .filter(|l| l.ready)
        else {
            defer_all(&groups);
            return false;
        };
        let mut ok = true;
        for (id, keys) in &groups {
            let defer = |keys: &[String]| {
                for key in keys {
                    records.defer(key);
                }
            };
            let land_without_writing = |keys: &[String]| -> bool {
                if !self.with_markers(|m| m.forget(&self.engine_profile, id)) {
                    for key in keys {
                        records.defer(key);
                    }
                    return false;
                }
                for key in keys {
                    records.landed(key);
                }
                true
            };
            if records.held() {
                defer(keys);
                ok = false;
                continue;
            }
            if !local.extensions.iter().any(|x| x.id == *id && x.syncable) {
                if !land_without_writing(keys) {
                    ok = false;
                }
                continue;
            }
            let Some(reply) = self.read_settings(id) else {
                defer(keys);
                ok = false;
                continue;
            };
            match reply.get("state").and_then(Value::as_str) {
                Some("ok") => {}
                Some("absent" | "kept") => {
                    if !land_without_writing(keys) {
                        ok = false;
                    }
                    continue;
                }
                _ => {
                    defer(keys);
                    ok = false;
                    continue;
                }
            }
            let mut removes: Vec<String> = Vec::new();
            let mut sets: Vec<(String, Value)> = Vec::new();
            let mut skipped = false;
            for key in keys {
                let Some((_, setting)) = parse_key(key) else {
                    skipped = true;
                    continue;
                };
                match visible.get(key) {
                    None => removes.push(setting.to_owned()),
                    Some(value) => match unwrap_setting(value) {
                        Some(v) => sets.push((setting.to_owned(), v.clone())),
                        None => skipped = true,
                    },
                }
            }
            let mut written = true;
            let mut accepted = false;
            let mut rem = removes.as_slice();
            let mut set = sets.as_slice();
            while !rem.is_empty() || !set.is_empty() {
                if records.held() {
                    written = false;
                    break;
                }
                let take_rem = rem.len().min(MAX_WRITE_ITEMS);
                let (rem_chunk, rem_rest) = rem.split_at(take_rem);
                rem = rem_rest;
                let take_set = set.len().min(MAX_WRITE_ITEMS - rem_chunk.len());
                let (set_chunk, set_rest) = set.split_at(take_set);
                set = set_rest;
                let map: Map<String, Value> = set_chunk.iter().cloned().collect();
                let remove: Vec<String> = rem_chunk.to_vec();
                match self.write_settings(id, map, remove) {
                    None => {
                        written = false;
                        break;
                    }
                    Some(reply) => match reply.get("state").and_then(Value::as_str) {
                        Some("ok") => {}
                        Some("absent" | "kept") => {
                            accepted = true;
                            break;
                        }
                        _ => {
                            written = false;
                            break;
                        }
                    },
                }
            }
            if written && !accepted && !skipped {
                for key in keys {
                    records.landed(key);
                }
            } else if written || accepted {
                if !land_without_writing(keys) {
                    ok = false;
                }
            } else {
                defer(keys);
                ok = false;
            }
        }
        ok && !records.held()
    }
}

pub fn reconcile(cx: &CycleContext, profile: &ProfileId, visible: &IndexMap<String, Value>) {
    if !data_engine::profile_open(cx, profile) || cx.host.quitting() {
        return;
    }
    let adapter = ExtensionSettingsAdapter::new(cx, profile);
    if adapter.with_markers(|m| m.is_unreadable()) {
        return;
    }
    let Some(local) = ExtensionsAdapter::new(cx, profile)
        .read()
        .filter(|l| l.ready)
    else {
        return;
    };
    let mut by_id: BTreeMap<String, Vec<(String, Value)>> = BTreeMap::new();
    for (key, value) in visible {
        let Some((id, setting)) = parse_key(key) else {
            continue;
        };
        let Some(v) = unwrap_setting(value) else {
            continue;
        };
        by_id
            .entry(id.to_owned())
            .or_default()
            .push((setting.to_owned(), v.clone()));
    }
    for e in &local.extensions {
        if !e.syncable || !is_valid_extension_id(&e.id) {
            continue;
        }
        let Some(entries) = by_id.get(&e.id) else {
            continue;
        };
        if cx.host.quitting() {
            return;
        }
        let Some(reply) = adapter.read_settings(&e.id) else {
            continue;
        };
        if reply.get("state").and_then(Value::as_str) != Some("ok") {
            continue;
        }
        let installed = reply.get("installed").and_then(Value::as_str);
        if adapter.with_markers(|m| m.matches(&adapter.engine_profile, &e.id, installed)) {
            continue;
        }
        let current = reply.get("values").and_then(Value::as_object);
        let set: Vec<(String, Value)> = entries
            .iter()
            .filter(|(setting, v)| {
                current.and_then(|c| c.get(setting)).map(canonical) != Some(canonical(v))
            })
            .cloned()
            .collect();
        let mut written = true;
        for chunk in set.chunks(MAX_WRITE_ITEMS) {
            if cx.host.quitting() {
                return;
            }
            let map: Map<String, Value> = chunk.iter().cloned().collect();
            match adapter.write_settings(&e.id, map, Vec::new()) {
                Some(reply) if reply.get("state").and_then(Value::as_str) == Some("ok") => {}
                _ => {
                    written = false;
                    break;
                }
            }
        }
        if written
            && e.enabled
            && let Some(installed) = installed
        {
            adapter.with_markers(|m| m.adopt(&adapter.engine_profile, &e.id, installed));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adapters::data_engine::fake;
    use crate::adapters::profile_adapters;
    use crate::adapters::tests_support::{MemoryTransport, run_cycle};
    use ardia_state::BrowserState;
    use ardia_state::sync_engine::scope::{
        ScopeOptions, ScopeState, SyncRecord, SyncScopeArgs, sync_scope,
    };
    use ardia_state::sync_engine::{Clock, format_hlc};
    use parking_lot::Mutex;
    use std::sync::Arc;

    const E1: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const E2: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

    struct FlakyDirSync {
        fail_dir_sync: std::sync::atomic::AtomicBool,
        fail_all: std::sync::atomic::AtomicBool,
    }

    impl crate::store::durable::Durable for FlakyDirSync {
        fn read(&self, path: &std::path::Path) -> std::io::Result<Option<Vec<u8>>> {
            crate::store::durable::RealFs.read(path)
        }
        fn list(&self, dir: &std::path::Path) -> std::io::Result<Vec<String>> {
            crate::store::durable::RealFs.list(dir)
        }
        fn exists(&self, path: &std::path::Path) -> bool {
            crate::store::durable::RealFs.exists(path)
        }
        fn create_dir(&self, path: &std::path::Path) -> std::io::Result<()> {
            crate::store::durable::RealFs.create_dir(path)
        }
        fn write_tmp(&self, path: &std::path::Path, bytes: &[u8]) -> std::io::Result<()> {
            if self.fail_all.load(std::sync::atomic::Ordering::Relaxed) {
                return Err(std::io::Error::other("write failed"));
            }
            crate::store::durable::RealFs.write_tmp(path, bytes)
        }
        fn fsync(&self, path: &std::path::Path) -> std::io::Result<()> {
            crate::store::durable::RealFs.fsync(path)
        }
        fn rename(&self, from: &std::path::Path, to: &std::path::Path) -> std::io::Result<()> {
            crate::store::durable::RealFs.rename(from, to)
        }
        fn fsync_dir(&self, dir: &std::path::Path) -> std::io::Result<()> {
            if self
                .fail_dir_sync
                .load(std::sync::atomic::Ordering::Relaxed)
            {
                return Err(std::io::Error::other("dir sync failed"));
            }
            crate::store::durable::RealFs.fsync_dir(dir)
        }
        fn remove(&self, path: &std::path::Path) -> std::io::Result<()> {
            crate::store::durable::RealFs.remove(path)
        }
        fn remove_dir_all(&self, path: &std::path::Path) -> std::io::Result<()> {
            crate::store::durable::RealFs.remove_dir_all(path)
        }
        fn lock(&self, path: &std::path::Path) -> std::io::Result<Box<dyn Send + Sync>> {
            crate::store::durable::RealFs.lock(path)
        }
        fn ubiquitous(&self, dir: &std::path::Path) -> bool {
            crate::store::durable::RealFs.ubiquitous(dir)
        }
    }

    fn ext(id: &str, enabled: bool) -> Value {
        json!({
            "id": id,
            "syncable": true,
            "version": "1.0",
            "approved": true,
            "fingerprint": "fp",
            "userDisabled": !enabled,
            "enabled": enabled,
            "incognito": false,
            "pinned": true,
        })
    }

    #[derive(Default)]
    struct World {
        extensions: Vec<Value>,
        settings: BTreeMap<String, Map<String, Value>>,
        installed: BTreeMap<String, String>,
        read_state: BTreeMap<String, String>,
        write_state: BTreeMap<String, String>,
        fail_write: HashSet<String>,
        writes: Vec<Value>,
    }

    fn serve(engine: &fake::FakeEngine, world: Arc<Mutex<World>>) {
        engine.answer(move |name, args| {
            let mut w = world.lock();
            match name {
                "ac_extensions_sync_state" => Some(json!({
                    "ready": true,
                    "extensions": w.extensions.clone(),
                    "pending": [],
                    "settling": [],
                    "queued": [],
                    "intents": [],
                })),
                "ac_extension_settings_read" => {
                    let id = args.get("id").and_then(Value::as_str)?.to_owned();
                    if let Some(state) = w.read_state.get(&id) {
                        return Some(json!({ "state": state }));
                    }
                    if !w.extensions.iter().any(|e| e["id"] == id.as_str()) {
                        return Some(json!({ "state": "absent" }));
                    }
                    let values = w.settings.get(&id).cloned().unwrap_or_default();
                    let mut reply = json!({ "state": "ok", "values": values });
                    if let Some(installed) = w.installed.get(&id) {
                        reply["installed"] = json!(installed);
                    }
                    Some(reply)
                }
                "ac_extension_settings_write" => {
                    let id = args.get("id").and_then(Value::as_str)?.to_owned();
                    w.writes.push(args.clone());
                    if w.fail_write.contains(&id) {
                        return Some(json!({ "state": "failed" }));
                    }
                    if let Some(state) = w.write_state.get(&id) {
                        return Some(json!({ "state": state }));
                    }
                    if !w.extensions.iter().any(|e| e["id"] == id.as_str()) {
                        return Some(json!({ "state": "absent" }));
                    }
                    let set = args
                        .get("set")
                        .and_then(Value::as_object)
                        .cloned()
                        .unwrap_or_default();
                    let remove: Vec<String> = args
                        .get("remove")
                        .and_then(Value::as_array)
                        .map(|l| {
                            l.iter()
                                .filter_map(Value::as_str)
                                .map(str::to_owned)
                                .collect()
                        })
                        .unwrap_or_default();
                    if set.len() + remove.len() > MAX_WRITE_ITEMS {
                        return Some(json!({ "state": "failed" }));
                    }
                    let entry = w.settings.entry(id).or_default();
                    for k in &remove {
                        entry.remove(k);
                    }
                    entry.extend(set);
                    Some(json!({ "state": "ok" }))
                }
                _ => None,
            }
        });
    }

    struct Mac {
        cx: CycleContext,
        engine: Arc<fake::FakeEngine>,
        world: Arc<Mutex<World>>,
    }

    fn mac(name: &str, extensions: Vec<Value>) -> Mac {
        let (cx, engine) = fake::context(BrowserState::default(), name);
        let world = Arc::new(Mutex::new(World {
            extensions,
            ..World::default()
        }));
        serve(&engine, world.clone());
        Mac { cx, engine, world }
    }

    impl Mac {
        fn install(&self, id: &str, installed: &str, enabled: bool, settings: Value) {
            let mut w = self.world.lock();
            w.extensions.retain(|e| e["id"] != id);
            w.extensions.push(ext(id, enabled));
            w.installed.insert(id.to_owned(), installed.to_owned());
            w.settings.insert(
                id.to_owned(),
                settings.as_object().cloned().unwrap_or_default(),
            );
        }

        fn uninstall(&self, id: &str) {
            let mut w = self.world.lock();
            w.extensions.retain(|e| e["id"] != id);
            w.settings.remove(id);
        }

        fn set_enabled(&self, id: &str, enabled: bool) {
            let mut w = self.world.lock();
            for e in w.extensions.iter_mut() {
                if e["id"] == id {
                    e["enabled"] = json!(enabled);
                    e["userDisabled"] = json!(!enabled);
                }
            }
        }

        fn set_syncable(&self, id: &str, syncable: bool) {
            let mut w = self.world.lock();
            for e in w.extensions.iter_mut() {
                if e["id"] == id {
                    e["syncable"] = json!(syncable);
                }
            }
        }

        fn set_settings(&self, id: &str, settings: Value) {
            self.world.lock().settings.insert(
                id.to_owned(),
                settings.as_object().cloned().unwrap_or_default(),
            );
        }

        fn settings(&self, id: &str) -> Value {
            Value::Object(
                self.world
                    .lock()
                    .settings
                    .get(id)
                    .cloned()
                    .unwrap_or_default(),
            )
        }

        fn writes(&self) -> Vec<Value> {
            self.world.lock().writes.clone()
        }

        fn clear_writes(&self) {
            self.world.lock().writes.clear();
        }

        fn marker(&self, id: &str) -> Option<String> {
            self.cx
                .memory
                .lock()
                .slot::<MarkerStore>(MARKERS_SLOT)
                .profiles
                .get("")
                .and_then(|m| m.get(id))
                .cloned()
        }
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

    fn cycle(transport: &MemoryTransport, state: &mut ScopeState, device: &str, mac: &Mac) {
        let profile = ProfileId::default_profile();
        run_cycle(transport, "p:x", state, device, adapter(&mac.cx, &profile));
        let visible = state.visible(EXTENSION_SETTINGS);
        reconcile(&mac.cx, &profile, &visible);
    }

    fn cycle_at(
        transport: &MemoryTransport,
        state: &mut ScopeState,
        device: &str,
        mac: &Mac,
        time: i64,
    ) {
        let profile = ProfileId::default_profile();
        let mut adapters = adapter(&mac.cx, &profile);
        let mut clock = Clock::with_clock(device, None, Arc::new(move || time));
        for record in state.records.values() {
            clock.observe(&record.h);
        }
        let now = move || time;
        sync_scope(SyncScopeArgs {
            scope: "p:x",
            state,
            transport,
            adapters: &mut adapters,
            clock: &mut clock,
            device,
            now: &now,
            options: ScopeOptions::default(),
        })
        .expect("the cycle runs");
        let visible = state.visible(EXTENSION_SETTINGS);
        reconcile(&mac.cx, &profile, &visible);
    }

    fn pair(transport: &MemoryTransport, a: &Mac, b: &Mac) -> (ScopeState, ScopeState) {
        let mut sa = joined();
        let mut sb = joining();
        cycle(transport, &mut sa, "AAAA", a);
        cycle(transport, &mut sb, "BBBB", b);
        cycle(transport, &mut sa, "AAAA", a);
        cycle(transport, &mut sb, "BBBB", b);
        (sa, sb)
    }

    fn pair_at(transport: &MemoryTransport, a: &Mac, b: &Mac, t: i64) -> (ScopeState, ScopeState) {
        let mut sa = joined();
        let mut sb = joining();
        cycle_at(transport, &mut sa, "AAAA", a, t);
        cycle_at(transport, &mut sb, "BBBB", b, t + 1);
        cycle_at(transport, &mut sa, "AAAA", a, t + 2);
        cycle_at(transport, &mut sb, "BBBB", b, t + 3);
        (sa, sb)
    }

    #[test]
    fn uninstalling_on_one_mac_never_deletes_the_settings_on_the_other() {
        let transport = MemoryTransport::default();
        let a = mac("AAAA", vec![]);
        let b = mac("BBBB", vec![]);
        a.install(E1, "1000", true, json!({ "theme": "dark" }));
        b.install(E1, "2000", true, json!({ "theme": "dark" }));
        let (mut sa, mut sb) = pair(&transport, &a, &b);
        let key = setting_key(E1, "theme");
        assert_eq!(a.settings(E1), json!({ "theme": "dark" }));
        assert_eq!(b.settings(E1), json!({ "theme": "dark" }));
        assert_eq!(a.marker(E1).as_deref(), Some("1000"));
        assert_eq!(b.marker(E1).as_deref(), Some("2000"));
        let ops = transport.all_ops().len();
        a.uninstall(E1);
        cycle(&transport, &mut sa, "AAAA", &a);
        cycle(&transport, &mut sb, "BBBB", &b);
        cycle(&transport, &mut sa, "AAAA", &a);
        assert_eq!(b.settings(E1), json!({ "theme": "dark" }));
        assert_eq!(transport.all_ops().len(), ops, "no tombstone is published");
        assert_eq!(sa.records[&key].v, json!({ "v": "dark" }));
        assert_eq!(sb.records[&key].v, json!({ "v": "dark" }));
    }

    #[test]
    fn uninstalling_and_reinstalling_with_fresh_defaults_restores_the_synced_settings() {
        let transport = MemoryTransport::default();
        let a = mac("AAAA", vec![]);
        let b = mac("BBBB", vec![]);
        a.install(E1, "1000", true, json!({ "theme": "dark" }));
        b.install(E1, "2000", true, json!({ "theme": "dark" }));
        let (mut sa, mut sb) = pair(&transport, &a, &b);
        let ops = transport.all_ops().len();
        a.uninstall(E1);
        cycle(&transport, &mut sa, "AAAA", &a);
        cycle(&transport, &mut sb, "BBBB", &b);
        assert_eq!(b.settings(E1), json!({ "theme": "dark" }));
        a.install(E1, "3000", true, json!({ "theme": "light" }));
        cycle(&transport, &mut sa, "AAAA", &a);
        cycle(&transport, &mut sb, "BBBB", &b);
        cycle(&transport, &mut sa, "AAAA", &a);
        assert_eq!(a.settings(E1), json!({ "theme": "dark" }));
        assert_eq!(b.settings(E1), json!({ "theme": "dark" }));
        assert_eq!(a.marker(E1).as_deref(), Some("3000"));
        assert_eq!(b.marker(E1).as_deref(), Some("2000"));
        assert_eq!(
            transport.all_ops().len(),
            ops,
            "the fresh defaults are never published"
        );
    }

    #[test]
    fn a_new_device_waits_for_the_extension_to_be_enabled_and_then_synced_values_win() {
        let transport = MemoryTransport::default();
        let a = mac("AAAA", vec![]);
        let b = mac("BBBB", vec![]);
        a.install(E1, "1000", true, json!({ "theme": "dark" }));
        b.install(E1, "2000", false, json!({}));
        let mut sa = joined();
        let mut sb = joining();
        cycle(&transport, &mut sa, "AAAA", &a);
        cycle(&transport, &mut sb, "BBBB", &b);
        assert_eq!(b.settings(E1), json!({ "theme": "dark" }));
        assert_eq!(
            b.marker(E1),
            None,
            "a disabled extension's marker is not saved"
        );
        b.clear_writes();
        cycle(&transport, &mut sb, "BBBB", &b);
        assert!(b.writes().is_empty(), "identical values are not rewritten");
        b.set_enabled(E1, true);
        b.set_settings(E1, json!({ "theme": "light" }));
        cycle(&transport, &mut sb, "BBBB", &b);
        assert_eq!(b.settings(E1), json!({ "theme": "dark" }));
        assert_eq!(b.marker(E1).as_deref(), Some("2000"));
        b.clear_writes();
        cycle(&transport, &mut sb, "BBBB", &b);
        assert!(b.writes().is_empty());
        cycle(&transport, &mut sa, "AAAA", &a);
        assert_eq!(a.settings(E1), json!({ "theme": "dark" }));
        assert_eq!(
            transport.all_ops().len(),
            1,
            "only the first Mac's value is ever published"
        );
    }

    #[test]
    fn a_failed_absent_kept_or_missing_read_publishes_and_deletes_nothing() {
        let transport = MemoryTransport::default();
        let a = mac("AAAA", vec![]);
        a.install(E1, "1000", true, json!({ "theme": "dark" }));
        let mut sa = joined();
        cycle(&transport, &mut sa, "AAAA", &a);
        let key = setting_key(E1, "theme");
        assert_eq!(sa.base[&key], "{\"v\":\"dark\"}");
        let ops = transport.all_ops().len();
        for mode in ["failed", "absent", "kept", "none"] {
            a.set_settings(E1, json!({ "theme": "light" }));
            if mode == "none" {
                a.engine
                    .failing
                    .lock()
                    .push("ac_extension_settings_read".to_owned());
            } else {
                a.world
                    .lock()
                    .read_state
                    .insert(E1.to_owned(), mode.to_owned());
            }
            a.clear_writes();
            cycle(&transport, &mut sa, "AAAA", &a);
            assert_eq!(sa.base[&key], "{\"v\":\"dark\"}", "{mode}");
            assert_eq!(sa.records[&key].v, json!({ "v": "dark" }), "{mode}");
            assert_eq!(transport.all_ops().len(), ops, "{mode}");
            assert!(a.writes().is_empty(), "{mode}");
            assert_eq!(a.settings(E1), json!({ "theme": "light" }), "{mode}");
            if mode == "none" {
                a.engine.failing.lock().clear();
            } else {
                a.world.lock().read_state.remove(E1);
            }
        }
        a.set_settings(E1, json!({}));
        a.world
            .lock()
            .read_state
            .insert(E1.to_owned(), "failed".to_owned());
        cycle(&transport, &mut sa, "AAAA", &a);
        assert_eq!(
            sa.base[&key], "{\"v\":\"dark\"}",
            "a removed key is not tombstoned"
        );
        assert_eq!(transport.all_ops().len(), ops);
    }

    #[test]
    fn edits_on_two_macs_merge_newer_wins_and_a_deletion_propagates() {
        let transport = MemoryTransport::default();
        let a = mac("AAAA", vec![]);
        let b = mac("BBBB", vec![]);
        a.install(E1, "1000", true, json!({ "a": "1", "b": "1" }));
        b.install(E1, "2000", true, json!({ "a": "1", "b": "1" }));
        let (mut sa, mut sb) = pair_at(&transport, &a, &b, 1_000);
        assert_eq!(a.settings(E1), json!({ "a": "1", "b": "1" }));
        assert_eq!(b.settings(E1), json!({ "a": "1", "b": "1" }));
        a.set_settings(E1, json!({ "a": "2", "b": "1" }));
        cycle_at(&transport, &mut sa, "AAAA", &a, 2_000);
        b.set_settings(E1, json!({ "a": "1", "b": "2" }));
        cycle_at(&transport, &mut sb, "BBBB", &b, 2_001);
        cycle_at(&transport, &mut sa, "AAAA", &a, 2_002);
        cycle_at(&transport, &mut sb, "BBBB", &b, 2_003);
        assert_eq!(a.settings(E1), json!({ "a": "2", "b": "2" }));
        assert_eq!(b.settings(E1), json!({ "a": "2", "b": "2" }));
        a.set_settings(E1, json!({ "a": "3", "b": "2" }));
        cycle_at(&transport, &mut sa, "AAAA", &a, 3_000);
        b.set_settings(E1, json!({ "a": "4", "b": "2" }));
        cycle_at(&transport, &mut sb, "BBBB", &b, 3_001);
        cycle_at(&transport, &mut sa, "AAAA", &a, 3_002);
        cycle_at(&transport, &mut sb, "BBBB", &b, 3_003);
        assert_eq!(a.settings(E1), json!({ "a": "4", "b": "2" }));
        assert_eq!(b.settings(E1), json!({ "a": "4", "b": "2" }));
        a.set_settings(E1, json!({ "a": "4" }));
        cycle_at(&transport, &mut sa, "AAAA", &a, 4_000);
        cycle_at(&transport, &mut sb, "BBBB", &b, 4_001);
        assert_eq!(a.settings(E1), json!({ "a": "4" }));
        assert_eq!(b.settings(E1), json!({ "a": "4" }));
    }

    #[test]
    fn null_values_colons_unicode_and_more_than_512_changes_are_carried_and_split() {
        let transport = MemoryTransport::default();
        let a = mac("AAAA", vec![]);
        let b = mac("BBBB", vec![]);
        a.install(
            E1,
            "1000",
            true,
            json!({ "nil": null, "a:b": "x", "ключ": "значение", "emoji🎉": { "nested": [1, 2] } }),
        );
        b.install(E1, "2000", true, json!({}));
        let (mut sa, mut sb) = pair(&transport, &a, &b);
        assert_eq!(sa.records[&setting_key(E1, "nil")].v, json!({ "v": null }));
        assert_eq!(sa.records[&setting_key(E1, "a:b")].v, json!({ "v": "x" }));
        assert_eq!(
            b.settings(E1),
            json!({ "nil": null, "a:b": "x", "ключ": "значение", "emoji🎉": { "nested": [1, 2] } })
        );
        let mut many = Map::new();
        for i in 0..600 {
            many.insert(format!("k{i}"), json!(i));
        }
        a.set_settings(E1, Value::Object(many));
        cycle(&transport, &mut sa, "AAAA", &a);
        b.clear_writes();
        cycle(&transport, &mut sb, "BBBB", &b);
        let writes = b.writes();
        assert_eq!(writes.len(), 2);
        assert_eq!(writes[0]["remove"].as_array().unwrap().len(), 4);
        assert_eq!(writes[0]["set"].as_object().unwrap().len(), 508);
        assert_eq!(writes[1]["remove"].as_array().unwrap().len(), 0);
        assert_eq!(writes[1]["set"].as_object().unwrap().len(), 92);
        assert_eq!(b.settings(E1).as_object().unwrap().len(), 600);
        let mut changed = Map::new();
        for i in 300..600 {
            changed.insert(format!("k{i}"), json!(i));
        }
        for i in 0..300 {
            changed.insert(format!("n{i}"), json!(i));
        }
        a.set_settings(E1, Value::Object(changed));
        cycle(&transport, &mut sa, "AAAA", &a);
        b.clear_writes();
        cycle(&transport, &mut sb, "BBBB", &b);
        let writes = b.writes();
        assert_eq!(writes.len(), 2);
        assert_eq!(writes[0]["remove"].as_array().unwrap().len(), 300);
        assert_eq!(writes[0]["set"].as_object().unwrap().len(), 212);
        assert_eq!(writes[1]["remove"].as_array().unwrap().len(), 0);
        assert_eq!(writes[1]["set"].as_object().unwrap().len(), 88);
        let got = b.settings(E1);
        let got = got.as_object().unwrap();
        assert_eq!(got.len(), 600);
        assert!(got.contains_key("k599") && got.contains_key("n299") && !got.contains_key("k0"));
    }

    #[test]
    fn extension_settings_are_off_by_default_and_gated_by_both_types() {
        let profile = ProfileId::default_profile();
        let (cx, engine) = fake::context(BrowserState::default(), "AAAA");
        let world = Arc::new(Mutex::new(World::default()));
        world.lock().extensions.push(ext(E1, true));
        world
            .lock()
            .installed
            .insert(E1.to_owned(), "1000".to_owned());
        serve(&engine, world);
        let has = |cx: &CycleContext| {
            profile_adapters(cx, &profile, false, false)
                .iter()
                .any(|a| a.prefix() == EXTENSION_SETTINGS)
        };
        assert!(!has(&cx), "extensionSettings is off by default");
        let transport = MemoryTransport::default();
        let mut state = joined();
        run_cycle(
            &transport,
            "p:x",
            &mut state,
            "AAAA",
            profile_adapters(&cx, &profile, false, false),
        );
        assert!(
            !engine
                .names()
                .iter()
                .any(|n| n.starts_with("ac_extension_settings_"))
        );
        cx.doc.lock().types.insert("extensionSettings".into(), true);
        assert!(has(&cx));
        cx.doc.lock().types.insert("extensions".into(), false);
        assert!(!has(&cx), "extensions off turns extension settings off too");
        cx.doc.lock().types.insert("extensions".into(), true);
        assert!(has(&cx));
        engine.calls.lock().clear();
        let mut state = joined();
        run_cycle(
            &transport,
            "p:x",
            &mut state,
            "AAAA",
            profile_adapters(&cx, &profile, false, false),
        );
        assert!(
            engine
                .names()
                .iter()
                .any(|n| n == "ac_extension_settings_read")
        );
    }

    #[test]
    fn one_extensions_failing_write_does_not_block_another_and_is_retried() {
        let transport = MemoryTransport::default();
        let a = mac("AAAA", vec![]);
        let b = mac("BBBB", vec![]);
        a.install(E1, "1000", true, json!({ "theme": "dark" }));
        a.install(E2, "1000", true, json!({ "theme": "dark" }));
        b.install(E1, "2000", true, json!({ "theme": "dark" }));
        b.install(E2, "2000", true, json!({ "theme": "dark" }));
        let (mut sa, mut sb) = pair(&transport, &a, &b);
        a.set_settings(E1, json!({ "theme": "light" }));
        a.set_settings(E2, json!({ "theme": "light" }));
        cycle(&transport, &mut sa, "AAAA", &a);
        b.world.lock().fail_write.insert(E1.to_owned());
        b.clear_writes();
        cycle(&transport, &mut sb, "BBBB", &b);
        assert_eq!(b.settings(E1), json!({ "theme": "dark" }));
        assert_eq!(b.settings(E2), json!({ "theme": "light" }));
        assert!(sb.unapplied.contains(&setting_key(E1, "theme")));
        assert!(!sb.unapplied.contains(&setting_key(E2, "theme")));
        assert_eq!(b.writes().len(), 2);
        b.clear_writes();
        cycle(&transport, &mut sb, "BBBB", &b);
        assert_eq!(b.settings(E1), json!({ "theme": "dark" }));
        assert_eq!(b.writes().len(), 1, "only the failing extension is retried");
        b.world.lock().fail_write.remove(E1);
        b.clear_writes();
        cycle(&transport, &mut sb, "BBBB", &b);
        assert_eq!(b.settings(E1), json!({ "theme": "light" }));
        assert!(sb.unapplied.is_empty());
        assert_eq!(b.writes().len(), 1);
        cycle(&transport, &mut sb, "BBBB", &b);
        assert_eq!(b.writes().len(), 1, "nothing is rewritten once applied");
    }

    #[test]
    fn an_unreadable_marker_file_publishes_and_deletes_nothing() {
        let transport = MemoryTransport::default();
        let a = mac("AAAA", vec![]);
        a.install(E1, "1000", true, json!({ "theme": "dark" }));
        let mut sa = joined();
        cycle(&transport, &mut sa, "AAAA", &a);
        let key = setting_key(E1, "theme");
        assert_eq!(sa.base[&key], "{\"v\":\"dark\"}");
        let ops = transport.all_ops().len();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(SETTINGS_DOC);
        std::fs::write(&path, b"{not json").unwrap();
        {
            let mut memory = a.cx.memory.lock();
            let store = memory.slot::<MarkerStore>(MARKERS_SLOT);
            *store = MarkerStore::default();
            store.load(Some(path.clone()));
            assert!(store.is_unreadable());
        }
        a.set_settings(E1, json!({}));
        a.clear_writes();
        cycle(&transport, &mut sa, "AAAA", &a);
        assert_eq!(sa.base[&key], "{\"v\":\"dark\"}");
        assert_eq!(transport.all_ops().len(), ops);
        assert!(a.writes().is_empty());
        assert_eq!(std::fs::read(&path).unwrap(), b"{not json");
    }

    #[test]
    fn a_record_for_an_extension_that_is_gone_or_kept_is_accepted_without_writing() {
        let transport = MemoryTransport::default();
        let a = mac("AAAA", vec![]);
        a.install(E1, "1000", true, json!({ "theme": "dark" }));
        let mut sa = joined();
        cycle(&transport, &mut sa, "AAAA", &a);
        let b = mac("BBBB", vec![]);
        let mut sb = joining();
        cycle(&transport, &mut sb, "BBBB", &b);
        assert!(sb.unapplied.is_empty());
        assert!(b.writes().is_empty());
        assert_eq!(
            sb.records[&setting_key(E1, "theme")].v,
            json!({ "v": "dark" })
        );
        let c = mac("CCCC", vec![]);
        c.install(E1, "2000", true, json!({}));
        c.world
            .lock()
            .read_state
            .insert(E1.to_owned(), "kept".to_owned());
        let mut sc = joining();
        cycle(&transport, &mut sc, "CCCC", &c);
        assert!(sc.unapplied.is_empty());
        assert!(c.writes().is_empty());
        assert_eq!(c.settings(E1), json!({}));
    }

    #[test]
    fn a_mac_that_lands_keys_without_writing_goes_back_through_reconcile() {
        for mode in ["kept", "not_syncable", "write_kept"] {
            let transport = MemoryTransport::default();
            let a = mac("AAAA", vec![]);
            let b = mac("BBBB", vec![]);
            a.install(E1, "1000", true, json!({ "a": "1", "b": "1", "c": "1" }));
            b.install(E1, "2000", true, json!({ "a": "1", "b": "1", "c": "1" }));
            let (mut sa, mut sb) = pair_at(&transport, &a, &b, 1_000);
            assert_eq!(a.marker(E1).as_deref(), Some("1000"));
            assert_eq!(b.marker(E1).as_deref(), Some("2000"));
            b.set_settings(E1, json!({ "a": "2", "b": "1", "d": "4" }));
            cycle_at(&transport, &mut sb, "BBBB", &b, 2_000);
            match mode {
                "kept" => {
                    a.world
                        .lock()
                        .read_state
                        .insert(E1.to_owned(), "kept".to_owned());
                }
                "not_syncable" => a.set_syncable(E1, false),
                _ => {
                    a.world
                        .lock()
                        .write_state
                        .insert(E1.to_owned(), "kept".to_owned());
                }
            }
            cycle_at(&transport, &mut sa, "AAAA", &a, 2_001);
            assert_eq!(a.marker(E1), None, "{mode}: the marker is dropped");
            assert_eq!(
                a.settings(E1),
                json!({ "a": "1", "b": "1", "c": "1" }),
                "{mode}"
            );
            assert_eq!(sa.base[&setting_key(E1, "a")], "{\"v\":\"2\"}", "{mode}");
            assert_eq!(sa.base[&setting_key(E1, "d")], "{\"v\":\"4\"}", "{mode}");
            assert!(!sa.base.contains_key(&setting_key(E1, "c")), "{mode}");
            let ops = transport.all_ops().len();
            a.world.lock().read_state.remove(E1);
            a.world.lock().write_state.remove(E1);
            a.set_syncable(E1, true);
            for time in 3_000..3_008 {
                cycle_at(&transport, &mut sa, "AAAA", &a, time);
                cycle_at(&transport, &mut sb, "BBBB", &b, time + 1);
            }
            assert_eq!(a.marker(E1).as_deref(), Some("1000"), "{mode}");
            assert_eq!(
                a.settings(E1),
                json!({ "a": "2", "b": "1", "c": "1", "d": "4" }),
                "{mode}: the deleted setting survives on A as a local extra and comes back"
            );
            assert_eq!(
                b.settings(E1),
                json!({ "a": "2", "b": "1", "c": "1", "d": "4" }),
                "{mode}"
            );
            assert_eq!(
                transport.all_ops().len(),
                ops + 1,
                "{mode}: only the surviving local extra is published again"
            );
            assert_eq!(
                transport.all_ops().last().unwrap(),
                &(setting_key(E1, "c"), json!({ "v": "1" })),
                "{mode}: the deleted setting comes back from A's local extra"
            );
            assert_eq!(
                sa.records[&setting_key(E1, "a")].v,
                json!({ "v": "2" }),
                "{mode}"
            );
            assert_eq!(
                sb.records[&setting_key(E1, "a")].v,
                json!({ "v": "2" }),
                "{mode}"
            );
            assert_eq!(
                sb.records[&setting_key(E1, "c")].v,
                json!({ "v": "1" }),
                "{mode}"
            );
        }
    }

    #[test]
    fn only_a_matching_marker_with_a_good_read_allows_a_tombstone_or_a_first_publish() {
        let profile = ProfileId::default_profile();
        let key = setting_key(E1, "theme");
        for installed in [false, true] {
            for marker_matches in [false, true] {
                for enabled in [false, true] {
                    for remote_exists in [false, true] {
                        for read_state in ["ok", "absent", "kept", "failed", "none"] {
                            let (cx, engine) = fake::context(BrowserState::default(), "AAAA");
                            let world = Arc::new(Mutex::new(World::default()));
                            {
                                let mut w = world.lock();
                                if installed {
                                    w.extensions.push(ext(E1, enabled));
                                    w.installed.insert(E1.to_owned(), "1000".to_owned());
                                    w.settings.insert(
                                        E1.to_owned(),
                                        json!({ "theme": "local" }).as_object().cloned().unwrap(),
                                    );
                                }
                                match read_state {
                                    "ok" => {}
                                    "none" => engine
                                        .failing
                                        .lock()
                                        .push("ac_extension_settings_read".to_owned()),
                                    other => {
                                        w.read_state.insert(E1.to_owned(), other.to_owned());
                                    }
                                }
                            }
                            serve(&engine, world);
                            if marker_matches {
                                let store = MarkerStore {
                                    loaded: true,
                                    in_memory: true,
                                    profiles: BTreeMap::from([(
                                        String::new(),
                                        BTreeMap::from([(E1.to_owned(), "1000".to_owned())]),
                                    )]),
                                    ..MarkerStore::default()
                                };
                                *cx.memory.lock().slot::<MarkerStore>(MARKERS_SLOT) = store;
                            }
                            let mut state = joined();
                            state
                                .base
                                .insert(key.clone(), "{\"v\":\"base\"}".to_owned());
                            if remote_exists {
                                state.put_record(
                                    &key,
                                    SyncRecord {
                                        h: format_hlc(1, 0, "REMOTE"),
                                        v: json!({ "v": "remote" }),
                                        o: ("REMOTE".to_owned(), 1),
                                    },
                                );
                            }
                            let mut adapters = adapter(&cx, &profile);
                            let extraction = adapters[0]
                                .extract(&ExtractContext::new(&state, 10))
                                .unwrap();
                            let has_value = extraction.values.contains_key(&key);
                            let ignored = extraction.ignore.as_ref().is_some_and(|i| i(&key));
                            let tombstone = !has_value && !ignored;
                            let publish = has_value && !ignored;
                            let read_ok = read_state == "ok";
                            let case = format!(
                                "installed={installed} marker={marker_matches} enabled={enabled} remote={remote_exists} read={read_state}"
                            );
                            assert!(
                                !tombstone || (installed && marker_matches && read_ok),
                                "tombstone without a matching marker and a good read: {case}"
                            );
                            assert!(
                                !publish
                                    || (installed
                                        && read_ok
                                        && (marker_matches || (enabled && !remote_exists))),
                                "publish outside the allowed states: {case}"
                            );
                            if installed && read_ok {
                                if marker_matches {
                                    assert!(publish && !tombstone, "{case}");
                                } else if remote_exists || !enabled {
                                    assert!(ignored && !has_value, "{case}");
                                } else {
                                    assert!(publish && !tombstone, "{case}");
                                }
                            } else {
                                assert!(ignored && !has_value, "{case}");
                            }
                        }
                    }
                }
            }
        }
        for installed in [false, true] {
            for marker_matches in [false, true] {
                for read_state in ["ok", "absent", "kept", "failed", "none"] {
                    for write_state in ["ok", "absent", "kept", "failed", "none"] {
                        let (cx, engine) = fake::context(BrowserState::default(), "AAAA");
                        let world = Arc::new(Mutex::new(World::default()));
                        {
                            let mut w = world.lock();
                            if installed {
                                w.extensions.push(ext(E1, true));
                                w.installed.insert(E1.to_owned(), "1000".to_owned());
                                w.settings.insert(
                                    E1.to_owned(),
                                    json!({ "theme": "local" }).as_object().cloned().unwrap(),
                                );
                            }
                            match read_state {
                                "ok" => {}
                                "none" => engine
                                    .failing
                                    .lock()
                                    .push("ac_extension_settings_read".to_owned()),
                                other => {
                                    w.read_state.insert(E1.to_owned(), other.to_owned());
                                }
                            }
                            if write_state != "ok" {
                                w.write_state.insert(E1.to_owned(), write_state.to_owned());
                            }
                        }
                        serve(&engine, world.clone());
                        if marker_matches {
                            let store = MarkerStore {
                                loaded: true,
                                in_memory: true,
                                profiles: BTreeMap::from([(
                                    String::new(),
                                    BTreeMap::from([(E1.to_owned(), "1000".to_owned())]),
                                )]),
                                ..MarkerStore::default()
                            };
                            *cx.memory.lock().slot::<MarkerStore>(MARKERS_SLOT) = store;
                        }
                        let state = joined();
                        let mut adapters = adapter(&cx, &profile);
                        let visible = IndexMap::from([(key.clone(), json!({ "v": "new" }))]);
                        let changed = IndexSet::from([key.clone()]);
                        let records = ApplyRecords::new(&state, 10, 0, true, &|| false);
                        let ok = adapters[0].apply(&visible, &changed, &records);
                        let deferred = records.deferred_keys().contains(&key);
                        let writes = world.lock().writes.len();
                        let wrote = installed && read_state == "ok" && write_state == "ok";
                        let marker_left = cx
                            .memory
                            .lock()
                            .slot::<MarkerStore>(MARKERS_SLOT)
                            .matches("", E1, Some("1000"));
                        let case = format!(
                            "installed={installed} marker={marker_matches} read={read_state} write={write_state}"
                        );
                        if deferred {
                            assert!(!ok, "{case}");
                            assert_eq!(marker_left, marker_matches, "{case}");
                        } else if wrote {
                            assert!(ok && writes > 0, "{case}");
                            assert_eq!(marker_left, marker_matches, "{case}");
                        } else {
                            assert!(ok, "{case}");
                            assert!(
                                !marker_left,
                                "keys landed without a write while the marker still matched: {case}"
                            );
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn keys_parse_only_with_a_valid_id_and_values_are_always_wrapped() {
        assert_eq!(parse_key(&setting_key(E1, "a:b")), Some((E1, "a:b")));
        assert_eq!(parse_key(&setting_key(E1, "")), Some((E1, "")));
        assert_eq!(parse_key("extset:short:x"), None);
        assert_eq!(parse_key(&format!("ext:{E1}:x")), None);
        assert_eq!(parse_key(&format!("extset:{}:x", "z".repeat(32))), None);
        assert_eq!(parse_key(&format!("extset:{E1}x")), None);
        assert_eq!(unwrap_setting(&json!({ "v": null })), Some(&Value::Null));
        assert_eq!(unwrap_setting(&json!({ "v": 1 })), Some(&json!(1)));
        assert_eq!(unwrap_setting(&json!({ "v": 1, "x": 2 })), None);
        assert_eq!(unwrap_setting(&json!(1)), None);
        assert_eq!(unwrap_setting(&json!({})), None);
    }

    #[test]
    fn sync_state_reads_enabled_and_falls_back_to_user_disabled() {
        let reply = json!({
            "ready": true,
            "extensions": [
                { "id": E1, "syncable": true, "enabled": true, "userDisabled": true },
                { "id": E2, "syncable": true, "enabled": false, "userDisabled": false },
                { "id": "cccccccccccccccccccccccccccccccc", "syncable": true, "userDisabled": true },
            ],
        });
        let local = crate::adapters::extensions::local_extensions(&reply).unwrap();
        assert!(local.extensions[0].enabled);
        assert!(!local.extensions[1].enabled);
        assert!(!local.extensions[2].enabled);
        assert!(local.extensions[2].user_disabled);
    }

    #[test]
    fn markers_round_trip_and_refuse_bad_documents() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(SETTINGS_DOC);
        let mut store = MarkerStore::default();
        store.load(Some(path.clone()));
        assert!(!store.is_unreadable());
        assert!(store.adopt("p1", E1, "1000"));
        let saved = std::fs::read(&path).unwrap();
        let parsed: Value = serde_json::from_slice(&saved).unwrap();
        assert_eq!(parsed["profiles"]["p1"][E1], json!("1000"));
        let mut again = MarkerStore::default();
        again.load(Some(path.clone()));
        assert!(again.matches("p1", E1, Some("1000")));
        assert!(!again.matches("p1", E1, Some("2000")));
        assert!(!again.matches("p1", E1, None));
        assert!(!again.matches("p2", E1, Some("1000")));
        assert!(!again.matches("p1", E2, Some("1000")));
        let bad_docs: [&[u8]; 7] = [
            b"{not json",
            br#"{"version":2,"profiles":{}}"#,
            br#"{"version":1}"#,
            br#"{"version":1,"profiles":{"p1":"x"}}"#,
            br#"{"version":1,"profiles":{"p1":{"x":5}}}"#,
            br#"{"version":1,"profiles":[]}"#,
            b"[]",
        ];
        for bad in bad_docs {
            std::fs::write(&path, bad).unwrap();
            let mut store = MarkerStore::default();
            store.load(Some(path.clone()));
            assert!(store.is_unreadable(), "{:?}", String::from_utf8_lossy(bad));
            assert!(!store.adopt("p1", E1, "1000"));
            assert_eq!(std::fs::read(&path).unwrap(), bad);
        }
        std::fs::write(&path, br#"{"version":1,"profiles":{}}"#).unwrap();
        let mut store = MarkerStore::default();
        store.load(Some(path));
        assert!(!store.is_unreadable());
        assert!(store.adopt("p1", E1, "1000"));
    }

    #[test]
    fn a_markers_document_over_its_cap_is_never_written_or_read() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(SETTINGS_DOC);
        ardia_fs::sparse_files::grow(&std::fs::File::create(&path).unwrap(), 1 << 40).unwrap();
        let mut store = MarkerStore::default();
        store.load(Some(path.clone()));
        assert!(store.is_unreadable());
        assert!(!store.adopt("p1", E1, "1000"));
        assert_eq!(std::fs::metadata(&path).unwrap().len(), 1 << 40);
        let small = dir.path().join("small.json");
        let mut store = MarkerStore::default();
        store.load(Some(small.clone()));
        store
            .profiles
            .entry("p1".into())
            .or_default()
            .insert(E1.into(), "1000".into());
        assert_eq!(
            store.save_outcome_with(&crate::store::durable::RealFs, 16),
            SaveOutcome::FailedHidden
        );
        assert!(!small.exists());
        assert_eq!(
            store.save_outcome_with(&crate::store::durable::RealFs, MAX_SETTINGS_FILE),
            SaveOutcome::Saved
        );
        assert!(small.exists());
    }

    #[test]
    fn a_visible_save_failure_retries_before_trusting_the_marker() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(SETTINGS_DOC);
        let fs = FlakyDirSync {
            fail_dir_sync: std::sync::atomic::AtomicBool::new(true),
            fail_all: std::sync::atomic::AtomicBool::new(false),
        };
        let mut store = MarkerStore::default();
        store.load(Some(path));
        assert!(!store.adopt_with(&fs, "p1", E1, "1000"));
        assert!(store.needs_flush);
        assert!(!store.matches("p1", E1, Some("1000")));
        assert!(!store.adopt_with(&fs, "p1", E1, "1000"));
        fs.fail_dir_sync
            .store(false, std::sync::atomic::Ordering::Relaxed);
        assert!(store.adopt_with(&fs, "p1", E1, "1000"));
        assert!(!store.needs_flush);
        assert!(store.matches("p1", E1, Some("1000")));

        let blocker = dir.path().join("not-a-dir");
        std::fs::write(&blocker, b"file").unwrap();
        let mut hidden = MarkerStore {
            loaded: true,
            path: Some(blocker.join(SETTINGS_DOC)),
            ..MarkerStore::default()
        };
        assert!(!hidden.adopt_with(&fs, "p1", E1, "1000"));
        assert!(!hidden.matches("p1", E1, Some("1000")));
        assert!(hidden.profiles.values().all(|m| m.is_empty()));
        assert!(!hidden.needs_flush);
        let mut unloaded = MarkerStore::default();
        assert!(unloaded.is_unreadable());
        assert!(!unloaded.adopt_with(&fs, "p1", E1, "1000"));
    }

    #[test]
    fn a_marker_that_cannot_be_dropped_durably_defers_the_keys() {
        let transport = MemoryTransport::default();
        let a = mac("AAAA", vec![]);
        let b = mac("BBBB", vec![]);
        a.install(E1, "1000", true, json!({ "theme": "dark" }));
        b.install(E1, "2000", true, json!({ "theme": "dark" }));
        let (mut sa, mut sb) = pair_at(&transport, &a, &b, 1_000);
        assert_eq!(b.marker(E1).as_deref(), Some("2000"));
        a.set_settings(E1, json!({ "theme": "light" }));
        cycle_at(&transport, &mut sa, "AAAA", &a, 2_000);
        let key = setting_key(E1, "theme");
        let dir = tempfile::tempdir().unwrap();
        let blocker = dir.path().join("not-a-dir");
        std::fs::write(&blocker, b"file").unwrap();
        let path = blocker.join(SETTINGS_DOC);
        let fs = FlakyDirSync {
            fail_dir_sync: std::sync::atomic::AtomicBool::new(false),
            fail_all: std::sync::atomic::AtomicBool::new(false),
        };
        {
            let mut memory = b.cx.memory.lock();
            let store = memory.slot::<MarkerStore>(MARKERS_SLOT);
            store.loaded = true;
            store.path = Some(path);
            store.profiles.insert(
                String::new(),
                BTreeMap::from([(E1.to_owned(), "2000".to_owned())]),
            );
        }
        b.world
            .lock()
            .read_state
            .insert(E1.to_owned(), "kept".to_owned());
        b.clear_writes();
        let profile = ProfileId::default_profile();
        let mut adapters = adapter(&b.cx, &profile);
        let mut clock = Clock::with_clock("BBBB", None, Arc::new(|| 2_001));
        for record in sb.records.values() {
            clock.observe(&record.h);
        }
        let now = || 2_001;
        sync_scope(SyncScopeArgs {
            scope: "p:x",
            state: &mut sb,
            transport: &transport,
            adapters: &mut adapters,
            clock: &mut clock,
            device: "BBBB",
            now: &now,
            options: ScopeOptions::default(),
        })
        .expect("the cycle runs");
        assert!(b.writes().is_empty());
        assert!(
            sb.unapplied.contains(&key),
            "the key is deferred, not landed"
        );
        assert_eq!(sb.base[&key], "{\"v\":\"dark\"}");
        assert_eq!(b.marker(E1).as_deref(), Some("2000"));
        let mut store = MarkerStore::default();
        store.load(Some(dir.path().join(SETTINGS_DOC)));
        assert!(store.adopt_with(&fs, "p1", E1, "1000"));
        fs.fail_dir_sync
            .store(true, std::sync::atomic::Ordering::Relaxed);
        assert!(!store.forget_with(&fs, "p1", E1));
        assert!(store.needs_flush);
        assert!(!store.matches("p1", E1, Some("1000")));
        fs.fail_dir_sync
            .store(false, std::sync::atomic::Ordering::Relaxed);
        assert!(store.forget_with(&fs, "p1", E1));
        assert!(!store.matches("p1", E1, Some("1000")));
        assert!(!store.needs_flush);
        assert!(store.profiles.get("p1").is_none_or(|m| !m.contains_key(E1)));
        assert!(store.forget_with(&fs, "p1", E1));
        let mut unloaded = MarkerStore::default();
        assert!(!unloaded.forget_with(&fs, "p1", E1));
    }
}
