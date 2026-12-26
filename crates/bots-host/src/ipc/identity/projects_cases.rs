use super::*;
use std::fs;

fn profile(host: &Host) -> String {
    host.roster_change("local", json!({
        "action":"bots.create","target":"local","operation_id":"skill-projects","name":"Atlas"
    })).unwrap()["bot"]["id"].as_str().unwrap().to_owned()
}

#[test]
fn registered_skill_projects_are_scoped_to_one_host_and_revoked_on_replacement() {
    let dir = crate::test_profile();
    let host = crate::open(dir.path()).unwrap();
    let bot = profile(&host);
    let project = dir.path().join("project");
    fs::create_dir_all(project.join(".agents/skills/brief")).unwrap();
    fs::write(project.join(".agents/skills/brief/SKILL.md"),
        "---\nname: Brief\ndescription: local planning help\n---\n").unwrap();
    host.replace_skill_projects(vec![SkillProjectRegistration::local("project", "Project", &project).unwrap()]).unwrap();

    let call = |projects| handle(&host, &json!({"bot":bot,"request":{
        "action":"skillProjects.scan","projects":projects
    }})).map(|value| value["data"].clone());
    let first = call(json!(["project", "missing"])).unwrap();
    assert_eq!(first["projects"][0]["status"], "local");
    assert_eq!(first["projects"][0]["skills"][0]["name"], "Brief");
    assert_eq!(first["projects"][1], json!({"repoId":"missing","name":"missing","status":"missing","skills":[]}));

    host.replace_skill_projects(vec![]).unwrap();
    assert_eq!(call(json!(["project"])).unwrap()["projects"][0]["status"], "missing");
    assert!(SkillProjectRegistration::local("project", "Project", std::path::Path::new("relative")).is_err());
    assert_eq!(call(json!(["/untrusted/path"])).unwrap_err().code, "invalid_request");
}
