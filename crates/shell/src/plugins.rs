//! Manages installed external plugins: scans `%LOCALAPPDATA%\Smooth\plugins`, starts enabled ones,
//! stops disabled ones, and forwards JSON updates and click callbacks.
use crate::jobs::{Link, Msg};
use crate::state::State;
use smooth_core::config::Island;
use smooth_core::plugins::{self, Id, Manifest};
use smooth_platform::plugins::{self as os, Event};
use smooth_platform::util;
use std::collections::HashMap;
use std::path::PathBuf;

pub fn dir() -> PathBuf {
    util::data_dir().join("plugins")
}

struct Running {
    manifest: Manifest,
    merged: bool,
    handle: os::Plugin,
    gen: u64,
}

#[derive(Default)]
pub struct Plugins {
    running: HashMap<Id, Running>,
    next_gen: u64,
}

impl Plugins {
    /// Scan `%LOCALAPPDATA%\Smooth\plugins\` for plugin folders and reconcile running processes.
    pub fn scan(&mut self, st: &mut State, link: &Link) {
        let root = dir();
        let mut found: Vec<(Id, Result<Manifest, String>)> = vec![];
        if let Ok(entries) = std::fs::read_dir(&root) {
            for e in entries.flatten() {
                let p = e.path();
                if !p.is_dir() {
                    continue;
                }
                let Some(folder) = e.file_name().into_string().ok() else { continue };
                let Some(id) = Id::new(&folder) else { continue };
                let toml_path = p.join("plugin.toml");
                let parsed = match std::fs::read_to_string(&toml_path) {
                    Ok(text) => plugins::manifest(id, &text),
                    Err(err) => Err(format!("plugin.toml: {err}")),
                };
                found.push((id, parsed));
            }
        }
        found.sort_by(|a, b| a.0.name().cmp(b.0.name()));
        st.plugins = found;
        self.sync(st, link);
    }

    /// Start enabled valid plugins (standalone or merged into an active built-in island)
    /// and stop disabled/removed/changed ones.
    pub fn sync(&mut self, st: &mut State, link: &Link) {
        let mut wanted: HashMap<Id, (Manifest, bool)> = st
            .cfg
            .bar
            .islands()
            .filter_map(|i| match i {
                Island::Plugin(id) => st.plugin(id).filter(|m| m.merges.is_none() || !st.cfg.bar.is_merged(id)).cloned().map(|m| (id, (m, false))),
                _ => None,
            })
            .collect();
        for (id, entry) in &st.plugins {
            if let Ok(m) = entry {
                if let Some(target) = m.merges {
                    if st.cfg.bar.is_merged(*id) && st.cfg.bar.zone(target).is_some() {
                        wanted.insert(*id, (m.clone(), true));
                    }
                }
            }
        }

        // Stop anything no longer enabled or whose manifest or merge mode changed.
        self.running.retain(|id, r| wanted.get(id).is_some_and(|(m, merged)| *m == r.manifest && *merged == r.merged));
        st.faces.retain(|id, _| wanted.contains_key(id));

        for (id, (manifest, merged)) in wanted {
            if !self.running.contains_key(&id) {
                self.start_one(id, manifest, merged, st, link);
            }
        }
    }

    /// Restart a specific plugin (e.g. after it exited or errored).
    pub fn restart(&mut self, id: Id, st: &mut State, link: &Link) {
        self.running.remove(&id);
        st.faces.remove(&id);
        if let Some(m) = st.plugin(id).cloned() {
            let merged = m.merges.is_some_and(|t| st.cfg.bar.is_merged(id) && st.cfg.bar.zone(t).is_some());
            self.start_one(id, m, merged, st, link);
        }
    }

    fn start_one(&mut self, id: Id, manifest: Manifest, merged: bool, st: &mut State, link: &Link) {
        self.next_gen += 1;
        let gen = self.next_gen;
        let folder = dir().join(id.name());
        let link = link.clone();
        match os::start(folder, manifest.command.clone(), manifest.interval, merged, move |ev| {
            link.send(Msg::Plugin(id, gen, ev));
        }) {
            Ok(handle) => {
                self.running.insert(id, Running { manifest, merged, handle, gen });
            }
            Err(e) => {
                st.faces.insert(id, Err(e.to_string()));
            }
        }
    }

    /// Deliver a row click to a running plugin.
    pub fn click(&self, id: Id, row_id: &str) {
        let Some(r) = self.running.get(&id) else { return };
        if r.manifest.interval == 0 {
            r.handle.send(plugins::click(row_id));
        } else {
            r.handle.send(row_id.to_string());
        }
    }

    /// Apply a process event to `st.faces`. Returns `true` if visible state changed.
    pub fn event(&mut self, id: Id, gen: u64, ev: Event, st: &mut State) -> bool {
        // Ignore stale events from a stopped or restarted generation.
        if self.running.get(&id).is_none_or(|r| r.gen != gen) {
            return false;
        }
        match ev {
            Event::Line(line) => {
                let Some(face) = plugins::face(&line) else { return false };
                let changed = st.faces.get(&id).is_none_or(|old| old.as_ref().ok() != Some(&face));
                if changed {
                    st.faces.insert(id, Ok(face));
                }
                changed
            }
            Event::End(why) => {
                st.faces.insert(id, Err(why));
                true
            }
        }
    }
}
