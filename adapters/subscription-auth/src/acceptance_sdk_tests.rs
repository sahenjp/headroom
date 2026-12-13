//! Same fixed fixture and SDK token callback as the live acceptance command.
//! The runtime is a private duplex peer, not an installed executable.
use super::*;
use crate::acceptance::{Probe, PROMPT};

#[tokio::test]
async fn acceptance_checks_one_fixed_sdk_prompt_then_releases_grant() {
    let mut mock = Mock::new(vec![
        reply(json!({"device_code":"synthetic","user_code":"UNIT-TEST","verification_uri":"https://github.com/login/device","expires_in":30,"interval":1})),
        reply(json!({"access_token":"ghu_fixture","refresh_token":"ghr_fixture","expires_in":28800,"token_type":"bearer","scope":""})),
    ]).await;
    let client_id = "unit-test-app";
    Probe::validate_app(client_id).unwrap();
    let login = Login::begin(mock.wire(), client_id).await.unwrap();
    let active = Arc::new(Mutex::new(login.finish().await.unwrap()));
    let fields = mock.next("/login/device/code").form();
    assert_eq!(fields.len(), 2);
    assert_eq!(fields["scope"], "offline_access");
    assert_eq!(fields["client_id"], client_id);
    mock.next("/login/oauth/access_token");
    let (app, mut peer) = tokio::io::duplex(64 * 1024);
    let (reader, writer) = tokio::io::split(app);
    let cwd = tempfile::tempdir().unwrap();
    let check =
        Probe::new("test-model")
            .unwrap()
            .one(std::future::pending(), async |model, input| {
                Runner::invoke(&active, reader, writer, cwd.path(), model, input).await
            });
    let runtime = async {
        let id = prepare(&mut peer, true, false).await;
        let prompt = receive(&mut peer).await;
        assert_eq!(prompt["method"], "session.sendAndWait");
        assert_eq!(prompt["params"]["prompt"], PROMPT);
        assert!(!prompt.to_string().contains("ghu_fixture"));
        result(&mut peer,&prompt,json!({
            "messageId":"request","aborted":false,"completionEventId":"idle",
            "response":{"id":"answer","timestamp":"2026-01-01T00:00:00Z",
                        "type":"assistant.message","data":{"messageId":"answer","content":"HEADROOM_OK"}}
        })).await;
        send(&mut peer,json!({"jsonrpc":"2.0","method":"session.event","params":{
            "sessionId":id,"event":{"id":"idle","timestamp":"2026-01-01T00:00:00Z","type":"session.idle","data":{}}
        }})).await;
        let detach = receive(&mut peer).await;
        assert_eq!(detach["method"], "session.detach");
        result(&mut peer, &detach, json!({"success":true})).await;
    };
    let (result, ()) = timeout(Duration::from_secs(8), async {
        tokio::join!(check, runtime)
    })
    .await
    .unwrap();
    assert_eq!(result, Ok(()));
    assert!(mock.requests.try_recv().is_err());
    let weak = Arc::downgrade(&active);
    drop(active);
    assert!(weak.upgrade().is_none());
}

#[tokio::test]
async fn acceptance_denies_broad_github_scope_at_login_and_refresh() {
    for refresh in [false, true] {
        let mut plan = vec![reply(
            json!({"device_code":"synthetic","user_code":"UNIT-TEST","verification_uri":"https://github.com/login/device","expires_in":30,"interval":1}),
        )];
        if refresh {
            plan.push(reply(json!({"access_token":"ghu_first","refresh_token":"ghr_first","expires_in":20,"token_type":"bearer","scope":""})));
        }
        plan.push(reply(json!({"access_token":"ghu_denied","refresh_token":"ghr_denied","expires_in":28800,"token_type":"bearer","scope":"repo"})));
        let mut mock = Mock::new(plan).await;
        let login = Login::begin(mock.wire(), "unit-test-app").await.unwrap();
        let session = login.finish().await;
        mock.next("/login/device/code");
        mock.next("/login/oauth/access_token");
        if refresh {
            let mut session = session.unwrap();
            assert_eq!(session.credential().await.err(), Some(Error::MissingGrant));
            assert_eq!(session.credential().await.err(), Some(Error::Reauthorize));
            mock.next("/login/oauth/access_token");
        } else {
            assert_eq!(session.err(), Some(Error::MissingGrant));
        }
        assert!(mock.requests.try_recv().is_err());
    }
}
