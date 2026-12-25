// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use super::*;
use serde_json::json;
use temps_core::data_keys::{KeyId, KeyPurpose};
use temps_core::key_provider::InstallationId;
use wiremock::matchers::{body_partial_json, header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const TOKEN: &str = "sentinel-token";

fn binding(key_id: &str) -> KeyBinding {
    KeyBinding::new(
        InstallationId::parse("installation-1").unwrap(),
        KeyId::parse(key_id).unwrap(),
        KeyPurpose::Certificates,
    )
}

fn write_credential(directory: &Path, name: &str, value: &str, mode: u32) {
    let path = directory.join(name);
    // An earlier one may be read-only.
    let _ = std::fs::remove_file(&path);
    std::fs::write(&path, value).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
    }
}

fn settings(directory: &Path, values: serde_json::Value) -> KeyProviderSettings {
    let serde_json::Value::Object(values) = values else {
        panic!("settings are an object");
    };
    KeyProviderSettings::new(values, directory)
}

/// A provider for `address` with a token in a file, and the file's directory.
fn with_token(address: &str) -> (VaultKeyProvider, tempfile::TempDir) {
    let directory = tempfile::tempdir().unwrap();
    write_credential(directory.path(), "token", &format!("{TOKEN}\n"), 0o600);
    let provider = VaultKeyProvider::new(&settings(
        directory.path(),
        json!({"address": address, "key": "temps", "token_file": "token"}),
    ))
    .expect("valid settings");
    (provider, directory)
}

fn rejected(values: serde_json::Value) -> String {
    let directory = tempfile::tempdir().unwrap();
    match VaultKeyProvider::new(&settings(directory.path(), values)) {
        Err(error @ KeyProviderError::InvalidSettings { .. }) => error.to_string(),
        Err(error) => panic!("another error: {error}"),
        Ok(provider) => panic!("accepted: {provider:?}"),
    }
}

#[test]
fn the_credential_only_goes_over_tls_or_to_this_machine() {
    for address in [
        "http://vault.internal:8200",
        "http://10.0.0.5:8200",
        "http://localhost.example.com",
        "http://127.0.0.1.example.com",
        "ftp://vault.internal",
        "vault.internal:8200",
        "https://user:secret@vault.internal",
        "https://vault.internal/v1",
        "https://vault.internal/?x=1",
        "not a url",
    ] {
        let message = rejected(json!({"address": address, "key": "k", "token_file": "t"}));
        assert!(message.contains("'address'"), "{address}: {message}");
        assert!(!message.contains("secret"), "{message}");
    }
    // Private addresses are what a Vault usually has.
    for address in [
        "https://vault.internal:8200",
        "https://10.0.0.5:8200/",
        "https://[fd00::1]:8200",
        "http://127.0.0.1:8200",
        "http://[::1]:8200",
        "http://localhost:8200",
    ] {
        parse_address(address).unwrap_or_else(|error| panic!("{address}: {error}"));
    }
}

#[test]
fn settings_that_cannot_be_meant_are_refused() {
    let address = "https://vault.internal";
    for (values, says) in [
        (json!({"address": address, "key": "k"}), "either"),
        (
            json!({"address": address, "key": "k", "token_file": "t",
                   "app_role": {"role_id": "r", "secret_id_file": "s"}}),
            "either",
        ),
        (
            json!({"address": address, "key": "../sys/seal", "token_file": "t"}),
            "'key'",
        ),
        (
            json!({"address": address, "key": "..", "token_file": "t"}),
            "'key'",
        ),
        (
            json!({"address": address, "key": "k?x", "token_file": "t"}),
            "'key'",
        ),
        (
            json!({"address": address, "key": "k", "mount": "a/../../sys", "token_file": "t"}),
            "'mount'",
        ),
        (
            json!({"address": address, "key": "k", "token": "hvs.x"}),
            "token",
        ),
        (
            json!({"address": address, "key": "k", "token_file": "t", "ca_file": "missing"}),
            "'ca_file'",
        ),
    ] {
        let message = rejected(values);
        assert!(message.contains(says), "{says}: {message}");
        assert!(!message.contains("hvs.x"), "{message}");
    }
}

#[cfg(unix)]
#[test]
fn a_credential_other_users_can_read_is_not_used() {
    let directory = tempfile::tempdir().unwrap();
    for (mode, accepted) in [(0o600, true), (0o400, true), (0o640, false), (0o604, false)] {
        write_credential(directory.path(), "token", TOKEN, mode);
        let read = read_credential("token_file", &directory.path().join("token"));
        assert_eq!(read.is_ok(), accepted, "{mode:o}");
        if let Err(error) = read {
            assert!(error.to_string().contains("chmod 600"), "{error}");
            assert!(!error.to_string().contains(TOKEN), "{error}");
        }
    }
    write_credential(directory.path(), "empty", " \n", 0o600);
    for name in ["empty", "missing", "."] {
        assert!(read_credential("token_file", &directory.path().join(name)).is_err());
    }
    write_credential(directory.path(), "long", &"x".repeat(9000), 0o600);
    assert!(read_credential("token_file", &directory.path().join("long")).is_err());
}

async fn answers(status: u16, body: serde_json::Value) -> KeyProviderError {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(status).set_body_json(body))
        .mount(&server)
        .await;
    let (provider, _directory) = with_token(&server.uri());
    provider
        .unwrap(&WrappedKey::new("vault:v1:x"), &binding("k1"))
        .await
        .expect_err("no key was given")
}

#[tokio::test]
async fn an_answer_is_told_apart_and_its_body_never_repeated() {
    let body = json!({"errors": ["sentinel-body"]});
    for (status, temporary) in [
        (400, false),
        (403, false),
        (404, false),
        (412, true),
        (429, true),
        (473, true),
        (500, true),
        (502, true),
        (503, true),
    ] {
        let error = answers(status, body.clone()).await;
        assert_eq!(error.is_temporary(), temporary, "{status}: {error}");
        assert!(
            temporary || matches!(error, KeyProviderError::Refused { .. }),
            "{status}: {error}"
        );
        let shown = format!("{error} {error:?}");
        assert!(!shown.contains("sentinel"), "{shown}");
    }
    for body in [
        body,
        json!({"data": {"plaintext": 5, "note": "sentinel-body"}}),
        json!({"data": {"plaintext": "sentinel-body"}}),
        json!({"data": {"plaintext": BASE64.encode(b"too short")}}),
        json!({"data": {"plaintext": "x".repeat(RESPONSE_LIMIT)}}),
    ] {
        let error = answers(200, body).await;
        assert!(
            matches!(error, KeyProviderError::InvalidAnswer { .. }),
            "{error}"
        );
        assert!(
            !format!("{error} {error:?}").contains("sentinel"),
            "{error}"
        );
    }
}

#[tokio::test]
async fn a_redirect_is_not_followed() {
    let elsewhere = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200))
        .expect(0)
        .mount(&elsewhere)
        .await;
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(307).insert_header("location", elsewhere.uri()))
        .mount(&server)
        .await;
    let (provider, _directory) = with_token(&server.uri());
    let error = provider
        .unwrap(&WrappedKey::new("vault:v1:x"), &binding("k1"))
        .await
        .expect_err("no key was given");
    assert!(
        matches!(error, KeyProviderError::InvalidAnswer { .. }),
        "{error}"
    );
}

#[tokio::test]
async fn a_vault_nobody_answers_for_is_unavailable() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    drop(listener);
    let (provider, _directory) = with_token(&format!("http://{address}"));
    let error = provider
        .wrap(&DataKey::generate().unwrap(), &binding("k1"))
        .await
        .expect_err("nobody is there");
    assert!(error.is_temporary(), "{error}");
    assert!(error.to_string().contains(&address.to_string()), "{error}");
}

/// A Vault that does not know `associated_data` ignores it: the wrapped key
/// would open in every row and installation.
#[tokio::test]
async fn a_key_that_would_not_be_bound_is_not_stored() {
    let server = MockServer::start().await;
    let key = DataKey::generate().unwrap();
    Mock::given(path("/v1/transit/encrypt/temps"))
        .and(header("X-Vault-Token", TOKEN))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({"data": {"ciphertext": "vault:v1:sealed"}})),
        )
        .mount(&server)
        .await;
    Mock::given(path("/v1/transit/decrypt/temps"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({"data": {"plaintext": BASE64.encode(key.expose())}})),
        )
        .mount(&server)
        .await;
    let (provider, _directory) = with_token(&server.uri());
    let error = provider.wrap(&key, &binding("k1")).await.err().unwrap();
    assert!(error.to_string().contains("aes256-gcm96"), "{error}");
}

#[tokio::test]
async fn an_expired_login_is_renewed_once() {
    let server = MockServer::start().await;
    let login = |token: &str| {
        ResponseTemplate::new(200).set_body_json(json!({"auth": {"client_token": token}}))
    };
    let credential = || body_partial_json(json!({"role_id": "role", "secret_id": "secret-id"}));
    Mock::given(path("/v1/auth/approle/login"))
        .and(credential())
        .respond_with(login("first"))
        .up_to_n_times(1)
        .mount(&server)
        .await;
    Mock::given(path("/v1/auth/approle/login"))
        .and(credential())
        .respond_with(login("second"))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(path("/v1/transit/decrypt/temps"))
        .and(header("X-Vault-Token", "first"))
        .respond_with(ResponseTemplate::new(403))
        .mount(&server)
        .await;
    let key = DataKey::generate().unwrap();
    Mock::given(path("/v1/transit/decrypt/temps"))
        .and(header("X-Vault-Token", "second"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({"data": {"plaintext": BASE64.encode(key.expose())}})),
        )
        .expect(2)
        .mount(&server)
        .await;
    let directory = tempfile::tempdir().unwrap();
    write_credential(directory.path(), "secret", "secret-id", 0o600);
    let provider = VaultKeyProvider::new(&settings(
        directory.path(),
        json!({"address": server.uri(), "key": "temps",
               "app_role": {"role_id": "role", "secret_id_file": "secret"}}),
    ))
    .unwrap();
    for _ in 0..2 {
        let opened = provider
            .unwrap(&WrappedKey::new("vault:v1:x"), &binding("k1"))
            .await
            .expect("the new login works");
        assert!(opened.is_same_as(&key));
    }
}

/// Against a real Vault in development mode; skipped without Docker.
#[tokio::test]
async fn a_real_vault_wraps_and_unwraps_and_keeps_bindings_apart() {
    use temps_test_containers::TestContainerExt;
    use testcontainers::core::{IntoContainerPort, WaitFor};
    use testcontainers::runners::AsyncRunner;
    use testcontainers::{GenericImage, ImageExt};

    const ROOT: &str = "root-for-this-test";
    let request = GenericImage::new("hashicorp/vault", "1.20")
        .with_exposed_port(8200.tcp())
        .with_wait_for(WaitFor::message_on_stdout("Development mode should NOT"))
        .with_env_var("VAULT_DEV_ROOT_TOKEN_ID", ROOT)
        .with_env_var("SKIP_SETCAP", "true")
        .with_test_labels();
    let vault = match request.start().await {
        Ok(vault) => vault,
        Err(error) => {
            println!("Skipping: no container runtime, or no Vault image: {error}");
            return;
        }
    };
    let port = vault.get_host_port_ipv4(8200).await.expect("its port");
    let address = format!("http://127.0.0.1:{port}");
    let http = reqwest::Client::new();
    let admin = |verb: Method, path: &str, body: serde_json::Value| {
        let request = http
            .request(verb, format!("{address}/v1/{path}"))
            .header("X-Vault-Token", ROOT)
            .json(&body);
        async move {
            let response = request.send().await.expect("Vault answers");
            assert!(response.status().is_success(), "{}", response.status());
            response.json::<serde_json::Value>().await.ok()
        }
    };
    let post = |path: &'static str, body| admin(Method::POST, path, body);
    post("sys/mounts/transit", json!({"type": "transit"})).await;
    post("transit/keys/temps", json!({"type": "aes256-gcm96"})).await;
    post("transit/keys/unbound", json!({"type": "rsa-2048"})).await;
    // What the documentation tells an administrator to allow, and no more.
    post(
        "sys/policies/acl/temps",
        json!({"policy": "path \"transit/encrypt/temps\" { capabilities = [\"update\"] }\n\
                          path \"transit/decrypt/temps\" { capabilities = [\"update\"] }"}),
    )
    .await;
    post("sys/auth/approle", json!({"type": "approle"})).await;
    post(
        "auth/approle/role/temps",
        json!({"token_policies": "temps", "token_ttl": "2s"}),
    )
    .await;
    let role_id = admin(Method::GET, "auth/approle/role/temps/role-id", json!({}))
        .await
        .unwrap()["data"]["role_id"]
        .as_str()
        .unwrap()
        .to_string();
    let secret_id = post("auth/approle/role/temps/secret-id", json!({}))
        .await
        .unwrap()["data"]["secret_id"]
        .as_str()
        .unwrap()
        .to_string();

    let directory = tempfile::tempdir().unwrap();
    write_credential(directory.path(), "secret-id", &secret_id, 0o600);
    write_credential(directory.path(), "root", ROOT, 0o600);
    let role = json!({"role_id": role_id, "secret_id_file": "secret-id"});
    let provider = |key: &str| {
        VaultKeyProvider::new(&settings(
            directory.path(),
            json!({"address": address, "key": key, "app_role": role}),
        ))
        .unwrap()
    };
    let by_role = provider("temps");
    assert_eq!(by_role.key_ref().as_str(), "vault:transit/temps");
    let key = DataKey::generate().unwrap();
    let wrapped = by_role.wrap(&key, &binding("k1")).await.expect("wrapped");
    let opened = by_role
        .unwrap(&wrapped, &binding("k1"))
        .await
        .expect("open");
    assert!(opened.is_same_as(&key));
    let error = by_role
        .unwrap(&wrapped, &binding("k2"))
        .await
        .err()
        .unwrap();
    assert!(matches!(error, KeyProviderError::Refused { .. }), "{error}");

    // After the key was rotated in Vault, and the login has expired.
    post("transit/keys/temps/rotate", json!({})).await;
    tokio::time::sleep(Duration::from_millis(2500)).await;
    let opened = by_role
        .unwrap(&wrapped, &binding("k1"))
        .await
        .expect("open");
    assert!(opened.is_same_as(&key));
    let newer = by_role.wrap(&key, &binding("k1")).await.expect("wrapped");
    assert!(newer.as_str().starts_with("vault:v2:"));

    // A key the policy does not name, and a wrong credential.
    let error = provider("other")
        .wrap(&key, &binding("k1"))
        .await
        .err()
        .unwrap();
    assert!(matches!(error, KeyProviderError::Refused { .. }), "{error}");
    let (stranger, _token) = with_token(&address);
    let error = stranger.wrap(&key, &binding("k1")).await.err().unwrap();
    assert!(matches!(error, KeyProviderError::Refused { .. }), "{error}");
    assert!(!error.to_string().contains(TOKEN), "{error}");

    // A type of key that authenticates nothing besides the value.
    let unbound = VaultKeyProvider::new(&settings(
        directory.path(),
        json!({"address": address, "key": "unbound", "token_file": "root"}),
    ))
    .unwrap();
    assert!(unbound.wrap(&key, &binding("k1")).await.is_err());

    // Sealed: it comes back once somebody opens it.
    let response = http
        .put(format!("{address}/v1/sys/seal"))
        .header("X-Vault-Token", ROOT)
        .send()
        .await
        .expect("Vault answers");
    assert!(response.status().is_success());
    let error = by_role
        .unwrap(&wrapped, &binding("k1"))
        .await
        .err()
        .unwrap();
    assert!(error.is_temporary(), "{error}");
}

#[cfg(unix)]
#[test]
fn a_credential_belongs_to_the_servers_user_or_to_root() {
    for (owner, user, accepted) in [
        (1000, 1000, true),
        (0, 1000, true),
        (0, 0, true),
        (1000, 0, false),
        (1001, 1000, false),
    ] {
        assert_eq!(may_own(owner, user), accepted, "{owner} {user}");
    }
}

/// A Vault on `localhost` with a certificate from `authority`, that gives `key`
/// to whoever asks over TLS. Its address.
fn vault_with_certificate(authority: &temps_core::node_pki::ClusterCa, key: &DataKey) -> String {
    use rustls::pki_types::{CertificateDer, PrivateKeyDer};
    use std::io::Write;

    let names = ["localhost".to_string()];
    let request = temps_core::node_pki::generate_node_keypair_csr("vault", &names).unwrap();
    let signed = temps_core::node_pki::sign_node_csr(
        &authority.cert_pem,
        &authority.key_pem,
        &request.csr_pem,
        &names,
    )
    .unwrap();
    let chain: Vec<CertificateDer> = rustls_pemfile::certs(&mut signed.cert_pem.as_bytes())
        .collect::<Result<_, _>>()
        .unwrap();
    let private: PrivateKeyDer = rustls_pemfile::private_key(&mut request.key_pem.as_bytes())
        .unwrap()
        .unwrap();
    let tls = Arc::new(
        rustls::ServerConfig::builder_with_provider(temps_core::tls_provider::crypto_provider())
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(chain, private)
            .unwrap(),
    );
    let body = json!({"data": {"plaintext": BASE64.encode(key.expose())}}).to_string();
    let answer = format!(
        "HTTP/1.1 200 OK\r\nconnection: close\r\ncontent-length: {}\r\n\r\n{body}",
        body.len()
    );
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for mut stream in listener.incoming().flatten() {
            let mut connection = rustls::ServerConnection::new(tls.clone()).unwrap();
            let mut stream = rustls::Stream::new(&mut connection, &mut stream);
            // A client that does not trust the certificate ends it here.
            if stream.read(&mut [0; 4096]).is_ok() {
                let _ = stream.write_all(answer.as_bytes());
                stream.conn.send_close_notify();
                let _ = stream.flush();
            }
        }
    });
    format!("https://localhost:{port}")
}

#[tokio::test]
async fn only_the_authorities_in_the_ca_file_can_vouch_for_vault() {
    let authority = temps_core::node_pki::generate_cluster_ca().unwrap();
    let other = temps_core::node_pki::generate_cluster_ca().unwrap();
    let key = DataKey::generate().unwrap();
    let address = vault_with_certificate(&authority, &key);
    let directory = tempfile::tempdir().unwrap();
    write_credential(directory.path(), "token", TOKEN, 0o600);
    std::fs::write(directory.path().join("right.pem"), &authority.cert_pem).unwrap();
    std::fs::write(directory.path().join("other.pem"), &other.cert_pem).unwrap();
    std::fs::write(directory.path().join("empty.pem"), "no certificate").unwrap();

    let provider = |ca_file: Option<&str>| {
        let mut values = json!({"address": address, "key": "temps", "token_file": "token"});
        if let Some(ca_file) = ca_file {
            values["ca_file"] = json!(ca_file);
        }
        VaultKeyProvider::new(&settings(directory.path(), values))
    };
    let wrapped = WrappedKey::new("vault:v1:x");
    let opened = provider(Some("right.pem"))
        .unwrap()
        .unwrap(&wrapped, &binding("k1"))
        .await
        .expect("the authority is trusted");
    assert_eq!(opened.expose(), key.expose());
    for ca_file in [Some("other.pem"), None] {
        let error = provider(ca_file)
            .unwrap()
            .unwrap(&wrapped, &binding("k1"))
            .await
            .expect_err("the authority is not trusted");
        assert!(
            matches!(&error, KeyProviderError::Unavailable { .. })
                && error.to_string().contains("certificate"),
            "{error}"
        );
    }
    let error = provider(Some("empty.pem")).unwrap_err().to_string();
    assert!(error.contains("no certificate"), "{error}");
}
