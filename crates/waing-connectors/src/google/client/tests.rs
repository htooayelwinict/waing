use super::*;

fn fixture()->Value {
    json!({"installed":{"client_id":"demo.apps.googleusercontent.com","client_secret":"fixture",
        "project_id":"example","token_uri":"https://invalid.example/token"}})
}

#[test]
fn desktop_configuration_round_trip_pins_endpoints() {
    let c=DesktopClient::import(fixture().to_string().as_bytes()).unwrap();
    let mut bytes=Vec::new();
    c.export(&mut bytes).unwrap();
    let copy=DesktopClient::import(&bytes).unwrap();
    assert_eq!(copy.id(),c.id());
    assert_eq!(copy.project(),Some("example"));
    assert_eq!(serde_json::from_slice::<Value>(&bytes).unwrap()["installed"]["token_uri"],
        "https://oauth2.googleapis.com/token");
}

#[test]
fn unrelated_grants_web_clients_and_malformed_configurations_are_refused() {
    for key in ["web","access_token","refresh_token"] {
        let mut file=fixture();
        file[key]=json!("unexpected");
        assert!(DesktopClient::import(file.to_string().as_bytes()).is_err());
    }
    let mut file=fixture();
    file["installed"]["client_secret"]=json!(" ");
    assert!(DesktopClient::import(file.to_string().as_bytes()).is_err());
    assert!(DesktopClient::import(&vec![b' ';65537]).is_err());
}
