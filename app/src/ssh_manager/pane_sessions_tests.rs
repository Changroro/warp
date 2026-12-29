use super::*;

fn session(directory: &str) -> PaneSshSession {
    PaneSshSession {
        profile_id: None,
        target: "root@remote".to_string(),
        directory: Some(directory.to_string()),
    }
}

#[test]
fn sessions_survive_a_restart_until_forgotten() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(PaneSshSession::FILE_NAME);

    let mut before = PaneSshSessions::load(Some(path.clone()));
    before.set_for_pane("a".to_string(), Some(session("/srv/a")));
    before.set_for_pane("b".to_string(), Some(session("/srv/b")));
    before.set_for_pane("b".to_string(), None);

    let after = PaneSshSessions::load(Some(path));
    assert_eq!(after.by_pane.get("a"), Some(&session("/srv/a")));
    assert_eq!(after.by_pane.get("b"), None);
}
