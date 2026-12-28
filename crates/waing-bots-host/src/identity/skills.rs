//! Settings and launch use the same admitted skill folders. Project paths
//! come from the host repository inventory, never from a scan request.
use super::{
    Host, Project, ProjectScan, Result, Skill, admit_skill, check_home, fault, homes, scan_directory,
};
use std::{
    collections::{HashMap, HashSet},
    fs,
    path::{Path, PathBuf},
};

fn folder_skills(folder: &Path) -> Vec<Skill> {
    let mut skills = Vec::new();
    scan_directory(folder, 4, &mut HashSet::new(), &mut skills);
    skills.sort_by_key(|skill| skill.name.to_lowercase());
    skills
}

pub(super) fn scan_with_root(project: Project<'_>) -> (ProjectScan, Option<PathBuf>) {
    let status = match project {
        Project::Local(path) => {
            for root in [".agents/skills", ".claude/skills"] {
                let folder = path.join(root);
                let skills = folder_skills(&folder);
                if !skills.is_empty() {
                    return (ProjectScan { status: "local", skills }, Some(folder));
                }
            }
            "local"
        }
        Project::Remote => "remote",
        Project::Missing => "missing",
    };
    (ProjectScan { status, skills: Vec::new() }, None)
}

pub struct SkillRepository<'a> {
    pub id: &'a str,
    pub name: &'a str,
    pub source: Project<'a>,
}

#[derive(Clone)]
pub struct ProjectSkill {
    pub name: String,
    pub description: String,
}

#[derive(Clone)]
pub struct SkillProjectView {
    pub repo_id: String,
    pub name: String,
    pub status: &'static str,
    pub skills_dir: Option<PathBuf>,
    pub skills: Vec<ProjectSkill>,
}

pub fn scan_skill_projects(
    ids: &[&str],
    repositories: &[SkillRepository<'_>],
) -> Result<Vec<SkillProjectView>> {
    if ids.len() > 500 || ids.iter().any(|id| id.is_empty()) {
        return Err(fault("invalid_request"));
    }
    let mut scanned = HashMap::new();
    let mut rows = Vec::with_capacity(ids.len());
    for &id in ids {
        let row = scanned.entry(id).or_insert_with(|| {
            let repo = repositories.iter().find(|repo| repo.id == id);
            let (scan, skills_dir) = scan_with_root(repo.map_or(Project::Missing, |r| r.source));
            SkillProjectView {
                repo_id: id.to_owned(),
                name: repo.map_or(id, |r| r.name).to_owned(),
                status: scan.status,
                skills_dir,
                skills: scan.skills.into_iter().map(|skill| ProjectSkill {
                    name: skill.name,
                    description: skill.description,
                }).collect(),
            }
        });
        rows.push(row.clone());
    }
    Ok(rows)
}

pub struct OwnSkill {
    pub name: String,
    pub description: String,
    pub folder: PathBuf,
    pub loaded_by: Vec<&'static str>,
}

pub struct OwnSkillView {
    pub skills_dir: PathBuf,
    pub skills: Vec<OwnSkill>,
    pub agent_only: Vec<OwnSkill>,
}

fn own_skills(home: &Path) -> OwnSkillView {
    let mut skills_dir = home.join("skills");
    let state = skills_dir.symlink_metadata();
    let mut own = Vec::new();
    // Own skills must be real, immediate children. Only agent roots may
    // link to existing folders, including the same skill through two names.
    if state.as_ref().is_ok_and(|m| m.is_dir())
        && let Ok(entries) = fs::read_dir(&skills_dir)
    {
        for entry in entries.flatten() {
            if !entry.file_name().as_encoded_bytes().starts_with(b".")
                && entry.file_type().is_ok_and(|t| t.is_dir())
                && let Some(skill) = admit_skill(&entry.path())
            {
                own.push(skill);
            }
        }
    }
    own.sort_by_key(|skill| skill.name.to_lowercase());
    let mut folders: HashSet<_> = own.iter().map(|skill| skill.folder.clone()).collect();
    let mut agent_only = Vec::new();
    let mut readers: HashMap<PathBuf, Vec<&'static str>> = HashMap::new();
    for (agent, folder) in [("claude", ".claude/skills"), ("agents", ".agents/skills")] {
        let root = home.join(folder);
        for skill in folder_skills(&root) {
            readers.entry(skill.folder.clone()).or_default().push(agent);
            if folders.insert(skill.folder.clone()) {
                if own.is_empty() && agent_only.is_empty()
                    && state.as_ref().is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
                {
                    skills_dir = root.clone();
                }
                agent_only.push(skill);
            }
        }
    }
    let mut view = |skill: Skill| OwnSkill {
        loaded_by: readers.remove(&skill.folder).unwrap_or_default(),
        name: skill.name,
        description: skill.description,
        folder: skill.folder,
    };
    OwnSkillView {
        skills_dir,
        skills: own.into_iter().map(&mut view).collect(),
        agent_only: agent_only.into_iter().map(view).collect(),
    }
}

impl Host {
    pub fn own_skill_view(&self, bot: &str) -> Result<OwnSkillView> {
        let parent = homes::home_parent(&self.state, false)?;
        let dir = homes::validate_update(&self.state, &parent, bot)?;
        let key = homes::home_key(&parent, &dir)?;
        self.identity_tx(bot, |db| check_home(db, bot, &key))?;
        // Scan outside the database lock and verify the same home on return.
        let home = crate::ipc::resolved_directory(&dir).map_err(|_| fault("home_conflict"))?;
        let view = own_skills(&home);
        homes::verify_home(&self.state, &parent, bot, &dir)?;
        self.identity_tx(bot, |db| check_home(db, bot, &key))?;
        Ok(view)
    }
}
