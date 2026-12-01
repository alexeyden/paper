use super::*;

// Disposable RSA key used only to sign the loopback issuer fixtures.
const FIXTURE_KEY: &str = concat!(
    "MIIEvwIBADANBgkqhkiG9w0BAQEFAASCBKkwggSlAgEAAoIBAQDNp6U95lC6_nRY5L2RdDydFd8TN1gdbY9Zn25HGxlf8ikr",
    "5995_Fsz1Kr8lPknkC2CXwYWJjCyZgpnax60rvz_vvmHJjlM88DXrvFHnKSEOfH4FbPtniPuOvzJxGvYNZNLnm0w-",
    "2aDkEr_WooEeo5fByEWr885cevDmYndeOvVEdoQ1-Dd2ffuZM3evvGG-tORYoaCkX0JHhupJhUgH44-jRD9YUatp-bJvIkib",
    "LKqRXvleE6aWx_2mAV4TyAqx4eUM8xm4mEQyn4ewSty0ImVasZHtjXBYCtyQK5qkwOrXoN4Fy4aExlvW6nsc9dIOMGAZkRkx",
    "HQgYFWIvWWmXeIPAgMBAAECggEAHCAWJ7SEtvDPcvbO0YKEOvbU8W5WD9Q-",
    "JhjOk_fp96az0xbc3R8no_DXn5U0y_XaW3mTvgS5ZTSHrg7G027DwqrYumR-XVP6vCSR8o7C1c3iQIugoK8feoMOXlO4F14g",
    "XQJM1vA9hrb9osA8SZIvQAzGuDERaz71ajnofRBUBGlegmSNwjOJycVrAHtmrAhTtf1YdPX1uCdt9vMe1R9USeYkZnhsJx0f",
    "6I2K6ixelKHbt3i1tIX7R0Gjol9pCBKLQT8oLAt2_UpUDZLJfN28MF0dcB7G4-",
    "eWrwIEzAXQc9fgyTnjx2wPBhRrCRYBDChjG5vBSANw5TGBOjTYX7WTEQKBgQD2nVVM5__azIwchWlHljqdlXC8p6jSNYuBwr",
    "QO23aVnDl9ysW2gVx8oyYJAcOYg3QiJlRjrOb1kvUpDeOVdPIp7Wr-Dm-",
    "D4Z1xbRjONQIP9qwJXTT3j1ThtJvAiy8nFe40hwK5riktqF7b_gI04W0AVgeIvNGv7UWUsqprj9RQ3wKBgQDVe0IZSrd5APv",
    "6g6-XyAo39we3Z5JO-d7ecGir-ISBHOxKIcGTgk_U6DpiB-ra5Tihuo7iMfDpqi7R4qb3-",
    "LIk0ETftxdOZzEpi3g0zpZ1N_p469nFlLCP1IWPGL19vODx-4AKJqeSdW8bm1OAgyytn8tCTkjbJ7rhjtUqY-ek0QKBgQCC-",
    "XAyFgzGMVhAVYJiaKDczF9BcnGwooti8Psb4OaL8pp9-",
    "lEi6nUqJKOwqOUufLIS6PRss4k95zyY_y1dVOy_472tDBGhoxMxCFXiPjjILaOUnZHh4Jed_4OwsLrsMTN_ZizGXH62JvOqN",
    "q8JUqfHQ-lgb5eVrZgErxbfZVXHVQKBgQDSV2EYRHskWajs-2U-",
    "2tXesKLEveL1t9M1PnKTxwjfolza6gmuSr5X2_zybDSmOyYijAuOqYBi6tC48mZre3ojNaY2-",
    "1KWaKyS752gAlFS67X6AQCQYeHZxZ9XEBxc0IafRpuw5MdFUjoIbHHI9PZHmGOQUEwOy0WiSraTzt4FkQKBgQCpVPneSOLQR",
    "FBpv0_4L5HJJnJNQjQ1uDfnAlsl0H7g-",
    "9z1FJqbPYeWBt43fMFy8vlHtRAFXlCrpDobBwrhDXsotiAD7UpGjPzGOYc4Q6BH1nQU6EYpp9SqEXAWz319U8bQdB9B_p6qv",
    "mS78dbI8bWYTX47ArqasoNLiItHfFVG1A",
);
const MODULUS: &str = concat!(
    "zaelPeZQuv50WOS9kXQ8nRXfEzdYHW2PWZ9uRxsZX_IpK-",
    "ffefxbM9Sq_JT5J5Atgl8GFiYwsmYKZ2setK78_775hyY5TPPA167xR5ykhDnx-BWz7Z4j7jr8ycRr2DWTS55tMPtmg5BK_1",
    "qKBHqOXwchFq_POXHrw5mJ3Xjr1RHaENfg3dn37mTN3r7xhvrTkWKGgpF9CR4bqSYVIB-",
    "OPo0Q_WFGrafmybyJImyyqkV75XhOmlsf9pgFeE8gKseHlDPMZuJhEMp-",
    "HsErctCJlWrGR7Y1wWArckCuapMDq16DeBcuGhMZb1up7HPXSDjBgGZEZMR0IGBViL1lpl3iDw",
);

const CLIENT: &str = "oaiapp_fixture";
const NOW: i64 = 1_800_000_000;

fn jwks() -> Value {
    json!({"keys":[{"kid":"fixture","kty":"RSA","alg":"RS256","n":MODULUS,"e":"AQAB"}]})
}

fn signed(claims: Value) -> String {
    let header = URL_SAFE_NO_PAD.encode(br#"{"alg":"RS256","kid":"fixture"}"#);
    let claims = URL_SAFE_NO_PAD.encode(serde_json::to_vec(&claims).unwrap());
    let input = format!("{header}.{claims}");
    let key = URL_SAFE_NO_PAD.decode(FIXTURE_KEY).unwrap();
    let signer = signature::RsaKeyPair::from_pkcs8(&key).unwrap();
    let mut signature = vec![0; signer.public().modulus_len()];
    signer
        .sign(
            &signature::RSA_PKCS1_SHA256,
            &SystemRandom::new(),
            input.as_bytes(),
            &mut signature,
        )
        .unwrap();
    format!("{input}.{}", URL_SAFE_NO_PAD.encode(signature))
}

fn claims(issuer: &str, nonce: &str) -> Value {
    json!({"iss":issuer,"aud":CLIENT,"sub":"fixture-subject","email":"fixture@example.test",
        "iat":NOW,"exp":NOW + 3600,"nonce":nonce})
}

#[test]
fn verifies_signature_and_exact_identity_claims() {
    let claims = claims(ISSUER, "nonce");
    let token = signed(claims.clone());
    let verify = |token: &str, client, nonce, issuer, now| {
        verify_identity(token, client, nonce, &jwks(), issuer, now)
    };
    assert_eq!(
        verify(&token, CLIENT, "nonce", ISSUER, NOW).unwrap().0,
        "fixture-subject"
    );
    assert!(verify(&token, "oaiapp_other", "nonce", ISSUER, NOW).is_err());
    assert!(verify(&token, CLIENT, "other", ISSUER, NOW).is_err());
    assert!(verify(&token, CLIENT, "nonce", "https://example.test", NOW).is_err());
    assert!(verify(&token, CLIENT, "nonce", ISSUER, NOW + 3600).is_err());
    let (_, sig) = token.rsplit_once('.').unwrap();
    let mut changed = claims;
    changed["sub"] = json!("wrong");
    let other = signed(changed);
    let (input, _) = other.rsplit_once('.').unwrap();
    assert!(verify(&format!("{input}.{sig}"), CLIENT, "nonce", ISSUER, NOW).is_err());
}

async fn request(listener: &TcpListener) -> (TcpStream, String, HashMap<String, String>) {
    use tokio::io::{AsyncBufReadExt, AsyncReadExt};
    let (socket, _) = timeout(Duration::from_secs(3), listener.accept())
        .await
        .unwrap()
        .unwrap();
    let mut input = BufReader::new(socket);
    let mut method = String::new();
    input.read_line(&mut method).await.unwrap();
    let mut length = 0;
    loop {
        let mut header = String::new();
        input.read_line(&mut header).await.unwrap();
        if header == "\r\n" {
            break;
        }
        if let Some(value) = header.to_ascii_lowercase().strip_prefix("content-length:") {
            length = value.trim().parse().unwrap();
        }
    }
    let mut body = vec![0; length];
    input.read_exact(&mut body).await.unwrap();
    let form = Url::parse(&format!(
        "http://localhost/?{}",
        String::from_utf8(body).unwrap()
    ))
    .unwrap()
    .query_pairs()
    .into_owned()
    .collect();
    (input.into_inner(), method, form)
}

async fn reply(mut socket: TcpStream, data: Value) {
    let body = data.to_string();
    socket
        .write_all(
            format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .as_bytes(),
        )
        .await
        .unwrap();
}

async fn redirect(uri: &str, state: &str, result: &str) -> u16 {
    use tokio::io::AsyncBufReadExt;
    let url = Url::parse(uri).unwrap();
    let mut socket = TcpStream::connect(("127.0.0.1", url.port().unwrap()))
        .await
        .unwrap();
    socket
        .write_all(
            format!("GET {CALLBACK}?state={state}&{result} HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n")
                .as_bytes(),
        )
        .await
        .unwrap();
    let mut status = String::new();
    BufReader::new(socket).read_line(&mut status).await.unwrap();
    status
        .split_ascii_whitespace()
        .nth(1)
        .unwrap()
        .parse()
        .unwrap()
}

async fn settled(auth: &Auth) -> Value {
    timeout(Duration::from_secs(3), async {
        loop {
            let status = auth.status();
            if status["pending"] == false {
                return status;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap()
}

#[tokio::test]
async fn loopback_sign_in_rotates_once_and_logout_revokes_latest_token() {
    sign_in_rotates_once_and_logout_revokes_latest_token(false).await;
}

#[tokio::test]
async fn pasted_redirect_completes_sign_in() {
    sign_in_rotates_once_and_logout_revokes_latest_token(true).await;
}

async fn sign_in_rotates_once_and_logout_revokes_latest_token(paste: bool) {
    use std::sync::atomic::{AtomicI64, Ordering};
    let directory = tempfile::tempdir().unwrap();
    let file = directory.path().join("credentials.json");
    let redactor = Arc::new(Redactor::default());
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let issuer = format!("http://{}", listener.local_addr().unwrap());
    let clock = Arc::new(AtomicI64::new(NOW));
    let mut auth = Auth::load(file.clone(), redactor.clone()).unwrap();
    auth.issuer.clone_from(&issuer);
    auth.clock = {
        let clock = clock.clone();
        Arc::new(move || {
            chrono::DateTime::from_timestamp(clock.load(Ordering::Relaxed), 0).unwrap()
        })
    };
    let auth = Arc::new(auth);

    let begin = auth.begin(None, None).await.unwrap();
    let authorize = Url::parse(begin["authorization_url"].as_str().unwrap()).unwrap();
    let fields: HashMap<_, _> = authorize.query_pairs().into_owned().collect();
    assert_eq!(fields["client_id"], REGISTER);
    assert_eq!(fields["resource"], RESOURCE);
    assert_eq!(fields["code_challenge_method"], "S256");
    assert_eq!(
        redirect(&fields["redirect_uri"], "wrong", "code=wrong").await,
        400
    );

    let nonce = fields["nonce"].clone();
    let challenge = fields["code_challenge"].clone();
    let redirect_uri = fields["redirect_uri"].clone();
    let (rotation_started, started) = tokio::sync::oneshot::channel();
    let (release_rotation, release) = tokio::sync::oneshot::channel();
    let fixture = tokio::spawn(async move {
        let (socket, method, form) = request(&listener).await;
        assert!(method.starts_with("POST /api/accounts/oauth/token "));
        assert_eq!(form["grant_type"], "authorization_code");
        assert_eq!(form["client_id"], CLIENT);
        assert_eq!(form["code"], "fixture-code");
        assert_eq!(form["redirect_uri"], redirect_uri);
        assert_eq!(
            challenge,
            URL_SAFE_NO_PAD.encode(digest::digest(
                &digest::SHA256,
                form["code_verifier"].as_bytes()
            ))
        );
        reply(socket, json!({"token_type":"Bearer","access_token":"fixture-access-1",
            "refresh_token":"fixture-refresh-1","expires_in":120,"id_token":signed(claims(&issuer, &nonce)),
            "scope":SCOPES})).await;
        let (socket, method, _) = request(&listener).await;
        assert!(method.starts_with("GET /.well-known/jwks.json "));
        reply(socket, jwks()).await;

        let (socket, _, form) = request(&listener).await;
        assert_eq!(form["grant_type"], "refresh_token");
        assert_eq!(form["refresh_token"], "fixture-refresh-1");
        rotation_started.send(()).unwrap();
        release.await.unwrap();
        reply(
            socket,
            json!({"token_type":"Bearer","access_token":"fixture-access-2",
            "refresh_token":"fixture-refresh-2","expires_in":3600}),
        )
        .await;

        let (socket, method, _) = request(&listener).await;
        assert!(method.starts_with("GET /.well-known/openid-configuration "));
        reply(
            socket,
            json!({"revocation_endpoint":format!("{issuer}/revoke")}),
        )
        .await;
        let (socket, method, form) = request(&listener).await;
        assert!(method.starts_with("POST /revoke "));
        assert_eq!(form["token"], "fixture-refresh-2");
        reply(socket, json!(null)).await;
    });

    let response = format!("code=fixture-code&client_id={CLIENT}");
    if paste {
        let flow_id = begin["flow_id"].as_str().unwrap();
        let uri = &fields["redirect_uri"];
        let csrf = &fields["state"];
        let callback = format!("{uri}?state={csrf}&{response}");
        for invalid in [
            format!("{uri}?state=wrong&{response}"),
            format!("{uri}?state={csrf}&state={csrf}&{response}"),
            format!("{uri}/other?state={csrf}&{response}"),
            format!("{uri}?state={csrf}&client_id={CLIENT}"),
        ] {
            assert!(auth.submit_redirect(flow_id, &invalid).is_err());
            assert_eq!(auth.status()["pending"], true);
        }
        assert!(auth.submit_redirect("stale-flow", &callback).is_err());
        auth.submit_redirect(flow_id, &format!(" {callback}\n"))
            .unwrap();
        assert!(auth.submit_redirect(flow_id, &callback).is_err());
    } else {
        assert_eq!(
            redirect(&fields["redirect_uri"], &fields["state"], &response).await,
            200
        );
    }
    let status = settled(&auth).await;
    assert_eq!(status["error"], Value::Null, "{status}");
    let id = auth.active().unwrap();
    assert_eq!(status["flow_id"], begin["flow_id"]);
    assert_eq!(status["account"], id);
    assert_eq!(fs::metadata(&file).unwrap().mode() & 0o777, 0o600);
    assert!(!status.to_string().contains("fixture-access"));
    assert!(!status.to_string().contains("fixture-code"));
    assert_eq!(redactor.text("fixture-refresh-1"), "[REDACTED]");

    clock.store(NOW + 90, Ordering::Relaxed);
    let first = {
        let auth = auth.clone();
        let id = id.clone();
        tokio::spawn(async move { auth.access(&id, None).await.unwrap() })
    };
    started.await.unwrap();
    let duplicate = auth.access(&id, None);
    let (_, (access, activity)) = tokio::join!(
        async {
            release_rotation.send(()).unwrap();
        },
        async { duplicate.await.unwrap() },
    );
    assert_eq!(access, "fixture-access-2");
    assert_eq!(first.await.unwrap().0, access);

    let reauth = auth
        .begin(Some(&id), Some("sheet-owner".into()))
        .await
        .unwrap();
    let authorize = Url::parse(reauth["authorization_url"].as_str().unwrap()).unwrap();
    let fields: HashMap<_, _> = authorize.query_pairs().into_owned().collect();
    assert_eq!(fields["client_id"], CLIENT);
    assert!(!auth.cancel(None));
    assert_eq!(
        auth.logout(Some(&id)).await.unwrap()["remote_revocation_confirmed"],
        true
    );
    let status = settled(&auth).await;
    assert_eq!(status["flow_id"], reauth["flow_id"]);
    assert_eq!(status["error"], "ChatGPT sign-in cancelled");
    let callback = Url::parse(&fields["redirect_uri"]).unwrap();
    assert!(TcpStream::connect(("127.0.0.1", callback.port().unwrap()))
        .await
        .is_err());
    assert!(auth.active().is_none());
    assert!(activity.is_cancelled());
    assert!(!auth.available(&id));
    assert!(auth.access(&id, None).await.is_err());
    assert!(!fs::read_to_string(file)
        .unwrap()
        .contains("fixture-refresh"));
    fixture.await.unwrap();
}

#[tokio::test]
async fn expiration_is_visible_to_a_status_reader() {
    let directory = tempfile::tempdir().unwrap();
    let mut auth = Auth::load(
        directory.path().join("credentials.json"),
        Arc::new(Redactor::default()),
    )
    .unwrap();
    auth.login_deadline = Duration::from_millis(20);
    let auth = Arc::new(auth);
    let flow = auth.begin(None, Some("owner".into())).await.unwrap();
    assert!(!auth.cancel(Some("other")));
    assert!(!auth.cancel(None));
    let status = settled(&auth).await;
    assert_eq!(status["flow_id"], flow["flow_id"]);
    assert_eq!(status["error"], "ChatGPT sign-in expired");
}

#[tokio::test]
async fn denial_and_cancellation_close_the_callback() {
    let directory = tempfile::tempdir().unwrap();
    let auth = Arc::new(
        Auth::load(
            directory.path().join("credentials.json"),
            Arc::new(Redactor::default()),
        )
        .unwrap(),
    );
    for denied in [true, false] {
        let begin = auth.begin(None, None).await.unwrap();
        let authorize = Url::parse(begin["authorization_url"].as_str().unwrap()).unwrap();
        let fields: HashMap<_, _> = authorize.query_pairs().into_owned().collect();
        if denied {
            redirect(
                &fields["redirect_uri"],
                &fields["state"],
                "error=access_denied",
            )
            .await;
        } else {
            auth.cancel(None);
        }
        let status = settled(&auth).await;
        assert_eq!(
            status["error"],
            if denied {
                "ChatGPT sign-in was denied"
            } else {
                "ChatGPT sign-in cancelled"
            }
        );
        let port = Url::parse(&fields["redirect_uri"]).unwrap().port().unwrap();
        assert!(TcpStream::connect(("127.0.0.1", port)).await.is_err());
    }
    let missing = Tokens {
        token_type: "Bearer".into(),
        access_token: "access".into(),
        refresh_token: "refresh".into(),
        scope: Some("openid".into()),
        expires_in: 60,
        id_token: None,
    };
    assert!(missing.credentials(NOW, None).is_err());
}
