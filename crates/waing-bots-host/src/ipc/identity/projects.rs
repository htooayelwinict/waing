//! Trusted per-host repository registrations for the identity skill picker.
//! IPC supplies opaque IDs only. Local filesystem roots enter through the
//! embedding API and are never projected back to a caller.
use crate::{Host, Result, fault, groups::secret_like, identity::{self, Project, SkillProjectView, SkillRepository}};
use nix::unistd::geteuid;
use std::{collections::HashSet, os::unix::fs::MetadataExt, path::{Path, PathBuf}};

pub(crate) const MAX_SKILL_PROJECTS: usize = 20;

enum Source {
    Local(PathBuf),
    Remote,
}

pub(crate) struct SkillProjectRegistration {
    id: String,
    name: String,
    source: Source,
}

fn text(value: &str) -> bool {
    !value.trim().is_empty()
        && value.encode_utf16().count() <= 512
        && !value.chars().any(char::is_control)
        && !secret_like(value)
}

fn id(value: &str) -> bool {
    text(value) && value.bytes().all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
}

impl SkillProjectRegistration {
    pub(crate) fn local(project_id: &str, name: &str, root: &Path) -> Result<Self> {
        if !id(project_id) || !text(name) || !root.is_absolute() {
            return Err(fault("invalid_request"));
        }
        let root = root.canonicalize().map_err(|_| fault("invalid_request"))?;
        let metadata = root.metadata().map_err(|_| fault("invalid_request"))?;
        if !metadata.is_dir() || metadata.uid() != geteuid().as_raw() || metadata.mode() & 0o022 != 0 {
            return Err(fault("invalid_request"));
        }
        Ok(Self { id: project_id.into(), name: name.into(), source: Source::Local(root) })
    }

    pub(crate) fn remote(project_id: &str, name: &str) -> Result<Self> {
        if !id(project_id) || !text(name) {
            return Err(fault("invalid_request"));
        }
        Ok(Self { id: project_id.into(), name: name.into(), source: Source::Remote })
    }
}

#[derive(Default)]
pub(crate) struct Registry {
    projects: Vec<SkillProjectRegistration>,
}

impl Registry {
    fn replace(&mut self, projects: Vec<SkillProjectRegistration>) -> Result<()> {
        if projects.len() > MAX_SKILL_PROJECTS {
            return Err(fault("invalid_request"));
        }
        let mut ids = HashSet::new();
        if projects.iter().any(|project| !ids.insert(&project.id)) {
            return Err(fault("invalid_request"));
        }
        self.projects = projects;
        Ok(())
    }

    fn scan(&self, ids: &[&str]) -> Result<Vec<SkillProjectView>> {
        if ids.len() > MAX_SKILL_PROJECTS || ids.iter().any(|project_id| !id(project_id)) {
            return Err(fault("invalid_request"));
        }
        let projects = self.projects.iter().map(|project| SkillRepository {
            id: &project.id,
            name: &project.name,
            source: match &project.source {
                Source::Local(path) => Project::Local(path),
                Source::Remote => Project::Remote,
            },
        }).collect::<Vec<_>>();
        identity::scan_skill_projects(ids, &projects)
    }
}

impl Host {
    /// Replace the embedding's complete trusted repository inventory. Successful
    /// replacement revokes every prior registration for this host instance.
    pub(crate) fn replace_skill_projects(&self, projects: Vec<SkillProjectRegistration>) -> Result<()> {
        self.skill_projects.lock().map_err(|_| fault("storage_error"))?.replace(projects)
    }

    /// Resolve caller-selected opaque IDs against this host's current registry.
    /// Missing IDs remain visible as missing and never trigger a filesystem read.
    pub(crate) fn scan_skill_projects(&self, ids: &[&str]) -> Result<Vec<SkillProjectView>> {
        self.skill_projects.lock().map_err(|_| fault("storage_error"))?.scan(ids)
    }
}
