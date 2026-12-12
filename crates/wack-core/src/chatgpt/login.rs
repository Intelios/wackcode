//! OpenAI's public native client flow. One attempt owns its listening socket, S256
//! verifier, state and nonce. Only a verified registration can be committed by Store.
//! No OAuth redirect, token or server text goes to a view, log or command line.

use super::*;
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD as BASE64};
use ring::{
    digest,
    rand::{SecureRandom, SystemRandom},
    signature,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::TcpListener,
};
use url::Url;

const DYNAMIC: &str = "dynamic_agent_client";
const SCOPE: &str = "openid profile email offline_access resource.invoke chatgpt.tokens.use.direct";
const INVALID: &str = "Could not verify the ChatGPT identity. Sign in again.";
const CALLBACK: &str = "The ChatGPT sign-in response was invalid. Try again.";
const PATH: &str = "/auth/callback";

pub struct Login {
    listener: std::net::TcpListener,
    url: Url,
    redirect: String,
    verifier: String,
    state: String,
    nonce: String,
    prior: Option<(String, Account)>,
}

/// Opaque to GPUI. The app commits this only if it still owns the pending attempt.
pub struct Verified {
    pub(super) prior: Option<String>,
    pub(super) account: Account,
}

fn random() -> Result<String, String> {
    let mut bytes = [0u8; 32];
    SystemRandom::new()
        .fill(&mut bytes)
        .map_err(|_| "Could not start secure sign-in.")?;
    Ok(BASE64.encode(bytes))
}

impl Login {
    pub(super) fn new(host: &str, prior: Option<(String, Account)>) -> Result<Self, String> {
        let error = |_| "Could not open the local ChatGPT sign-in callback. Try again.";
        let listener = std::net::TcpListener::bind("127.0.0.1:0").map_err(error)?;
        listener.set_nonblocking(true).map_err(error)?;
        let redirect = format!("http://{}{PATH}", listener.local_addr().map_err(error)?);
        let (verifier, state, nonce) = (random()?, random()?, random()?);
        let challenge = BASE64.encode(digest::digest(&digest::SHA256, verifier.as_bytes()));
        let mut url = Url::parse(&format!("{ISSUER}/api/accounts/authorize")).unwrap();
        url.query_pairs_mut().extend_pairs([
            ("response_type", "code"),
            ("redirect_uri", &redirect),
            ("resource", CHATGPT_API),
            ("scope", SCOPE),
            ("ext_agent_host_id", host),
            ("nonce", &nonce),
            ("state", &state),
            ("code_challenge", &challenge),
            ("code_challenge_method", "S256"),
        ]);
        if let Some((_, account)) = &prior {
            url.query_pairs_mut().append_pair("client_id", &account.client_id);
            // Keep all tokens out of browser URLs, including the optional ID token hint.
            if account.status() == Status::Permission {
                url.query_pairs_mut().append_pair("prompt", "consent");
            }
        } else {
            url.query_pairs_mut()
                .append_pair("client_id", DYNAMIC)
                .append_pair("agent_name_hint", "WackCode");
        }
        Ok(Self {
            listener,
            url,
            redirect,
            verifier,
            state,
            nonce,
            prior,
        })
    }

    pub fn browser_url(&self) -> &str {
        self.url.as_str()
    }

    pub async fn finish(self) -> Result<Verified, String> {
        tokio::time::timeout(
            Duration::from_secs(300),
            self.run(TOKEN, &format!("{ISSUER}/.well-known/jwks.json")),
        )
        .await
        .map_err(|_| "ChatGPT sign-in expired. Try again.")?
    }

    async fn run(self, token_endpoint: &str, jwks: &str) -> Result<Verified, String> {
        let listener = TcpListener::from_std(self.listener).map_err(|_| CALLBACK)?;
        let expected = self.prior.as_ref().map(|(_, a)| a.client_id.as_str());
        let (code, client_id) = loop {
            let (mut stream, _) = listener.accept().await.map_err(|_| CALLBACK)?;
            let read = async {
                use tokio::io::AsyncReadExt;
                let mut line = String::new();
                let mut reader = BufReader::new((&mut stream).take(16384));
                reader.read_line(&mut line).await.ok()?;
                let mut header = String::new();
                loop {
                    header.clear();
                    if reader.read_line(&mut header).await.ok()? == 0 {
                        return None;
                    }
                    if header == "\r\n" || header == "\n" {
                        break;
                    }
                }
                let target = line.strip_prefix("GET ")?.split_once(" HTTP/")?.0;
                callback(target, &self.state, expected)
            };
            let response = tokio::time::timeout(Duration::from_secs(3), read).await.ok().flatten();
            let message = if matches!(response, Some(Ok(_))) {
                "Return to WackCode to finish signing in."
            } else {
                "Sign-in was not completed. Return to WackCode."
            };
            let reply = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/plain; charset=utf-8\r\nCache-Control: no-store\r\nReferrer-Policy: no-referrer\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{message}",
                message.len()
            );
            let _ = stream.write_all(reply.as_bytes()).await;
            if let Some(outcome) = response {
                break outcome?;
            }
        };
        drop(listener);
        let http = http().map_err(|e| e.message)?;
        let reply = http
            .post(token_endpoint)
            .form(&[
                ("grant_type", "authorization_code"),
                ("client_id", &client_id),
                ("code", &code),
                ("code_verifier", &self.verifier),
                ("redirect_uri", &self.redirect),
                ("resource", CHATGPT_API),
            ])
            .send()
            .await
            .map_err(|_| UNREACHABLE)?;
        let (status, body) = json_reply(reply).await.map_err(|e| e.message)?;
        if status != 200 {
            return Err("ChatGPT did not complete sign-in. Try again.".into());
        }
        let tokens: Tokens = serde_json::from_value(body).map_err(|_| "ChatGPT did not complete sign-in. Try again.")?;
        let reply = http.get(jwks).send().await.map_err(|_| UNREACHABLE)?;
        let (status, keys) = json_reply(reply).await.map_err(|e| e.message)?;
        if status != 200 {
            return Err(INVALID.into());
        }
        let claims = verify(&tokens.id_token, &keys, &client_id, &self.nonce)?;
        if self.prior.as_ref().is_some_and(|(_, a)| a.subject != claims.sub) {
            return Err("Choose the original ChatGPT account or add a new connection.".into());
        }
        let mut account = Account {
            client_id,
            subject: claims.sub,
            email: claims.email,
            ..Account::default()
        };
        account.apply(tokens, false)?;
        Ok(Verified {
            prior: self.prior.map(|(id, _)| id),
            account,
        })
    }
}

// Ignore unrelated local requests. A correct state consumes this attempt exactly once.
fn callback(target: &str, state: &str, expected: Option<&str>) -> Option<Result<(String, String), String>> {
    let query = target.strip_prefix(PATH)?.strip_prefix('?')?;
    let mut fields = std::collections::HashMap::new();
    for (key, value) in url::form_urlencoded::parse(query.as_bytes()) {
        if fields.insert(key, value).is_some() {
            return None;
        }
    }
    if fields.get("state")? != state {
        return None;
    }
    if fields.contains_key("error") {
        return Some(Err("ChatGPT sign-in was declined. Your connections are unchanged.".into()));
    }
    let client = fields.get("client_id").map(|s| s.as_ref()).or(expected).unwrap_or_default();
    let code = fields.get("code").map(|s| s.as_ref()).unwrap_or_default();
    if code.is_empty() || client.is_empty() || client == DYNAMIC || expected.is_some_and(|saved| saved != client) {
        return Some(Err(CALLBACK.into()));
    }
    Some(Ok((code.to_string(), client.to_string())))
}

#[derive(Deserialize)]
struct Claims {
    iss: String,
    aud: Value,
    azp: Option<String>,
    nonce: String,
    sub: String,
    #[serde(default)]
    email: String,
    exp: u64,
    nbf: Option<u64>,
    iat: u64,
}

// Only OpenAI's pinned RS256 issuer. No keys or key URLs supplied by a token are trusted.
fn verify(token: &str, keys: &Value, client: &str, nonce: &str) -> Result<Claims, String> {
    let (signed, signature) = token.rsplit_once('.').ok_or(INVALID)?;
    let (header, claims) = signed.split_once('.').ok_or(INVALID)?;
    let decode = |s: &str| BASE64.decode(s).map_err(|_| INVALID);
    let header: Value = serde_json::from_slice(&decode(header)?).map_err(|_| INVALID)?;
    let kid = header["kid"].as_str().filter(|s| !s.is_empty()).ok_or(INVALID)?;
    if header["alg"] != "RS256" || header.get("crit").is_some() {
        return Err(INVALID.into());
    }
    let key = keys["keys"]
        .as_array()
        .ok_or(INVALID)?
        .iter()
        .find(|k| {
            k["kid"] == kid
                && k["kty"] == "RSA"
                && (k["use"].is_null() || k["use"] == "sig")
                && (k["alg"].is_null() || k["alg"] == "RS256")
        })
        .ok_or(INVALID)?;
    let rsa = signature::RsaPublicKeyComponents {
        n: decode(key["n"].as_str().ok_or(INVALID)?)?,
        e: decode(key["e"].as_str().ok_or(INVALID)?)?,
    };
    rsa.verify(&signature::RSA_PKCS1_2048_8192_SHA256, signed.as_bytes(), &decode(signature)?)
        .map_err(|_| INVALID)?;
    let claims: Claims = serde_json::from_slice(&decode(claims)?).map_err(|_| INVALID)?;
    validate(&claims, client, nonce)?;
    Ok(claims)
}

fn validate(c: &Claims, client: &str, nonce: &str) -> Result<(), String> {
    let valid_aud = c.aud == client || c.aud.as_array().is_some_and(|a| a.len() == 1 && a[0] == client);
    let now = now();
    if !valid_aud
        || c.azp.as_deref().is_some_and(|s| s != client)
        || c.iss != ISSUER
        || c.nonce != nonce
        || c.exp <= now
        || c.iat > now + 60
        || c.nbf.is_some_and(|t| t > now)
        || c.sub.is_empty()
    {
        return Err(INVALID.into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    // Signed with a disposable test key. Only the public modulus and test vector are kept.
    const MODULUS: &str = "ywjjbcqgkH9fvphdY8_HXYkpJV-DEeewX550bkojnu4xy4mDGaWbDUwP0akiXah-64aL9krRdkjDUUAEw8rtpxYKsf2TkHS3sMwe4qg9_OlyAopACQIQQRYwGlM7rZ8S6ov5tZ9RFrEGfOnVHOX0svqWVULjSzrtWNzHlmvfzlTmLqJq6k_WnvxsmkWxFd55yjDT2HfuuCW4NErHVN5o2jZmTezTGc42Hgg4XadSyOihLhFBSVB8N8rAr3Px6LJV6B7bGdq_r77LaZjxu5yYresMtM0zxFnd-mBlvuWn7ig8_A6RYVqsfwyWaTim0ubeTguTjQFFED3jJOomU1UFaQ";
    const SIGNED: &str = "eyJhbGciOiJSUzI1NiIsImtpZCI6ImxvY2FsLXRlc3QifQ.eyJpc3MiOiJodHRwczovL2F1dGgub3BlbmFpLmNvbSIsInN1YiI6InRlc3QtdXNlciIsImVtYWlsIjoiYWxleEBleGFtcGxlLmludmFsaWQiLCJhdWQiOiJpc3N1ZWQtdGVzdCIsImlhdCI6MTcwMDAwMDAwMCwiZXhwIjo0MTAyNDQ0ODAwLCJub25jZSI6InRlc3Qtbm9uY2UifQ.Wl6jhq3gLRY9UgDl0Aefb0b08fOT1Y__oQsp4FxxxF8Mnzgm5AKBO4jqYM05DiXRUeWCTliRMKZO42xzcjO2L_5CC18mhrS3YJDTSYlspokhNT474ASfp5gSz964bazWB-6YHmRNaqTOVoieJykFZH9OJm9R_CJVaEeYbSuk6jdjGS4cRM0D8L28Ljh4nuAn9oqQVAI-vAz3EVHbOrGYTuEtbt8bqybhltVQOwK7_MqEa2T8KdOP1Or0UI8HSQc1JD39MiEYtb13J9lhBj6WHHfm6xEWc7ragqPOdThvJb_X_ZCO_CrDRL6LpRRTXthngP5EFI0xbwSgAe7K1LBn6w";
    fn keys() -> Value {
        json!({"keys":[{"kid":"local-test","kty":"RSA","n":MODULUS,"e":"AQAB"}]})
    }

    #[test]
    fn validates_signature_issuer_time_nonce_and_registration() {
        let mut c = verify(SIGNED, &keys(), "issued-test", "test-nonce").unwrap();
        assert!(verify(SIGNED, &keys(), "other", "test-nonce").is_err());
        assert!(verify(SIGNED, &keys(), "issued-test", "other").is_err());
        assert!(verify(&format!("{SIGNED}bad"), &keys(), "issued-test", "test-nonce").is_err());
        c.iss = "other".into();
        assert!(validate(&c, "issued-test", "test-nonce").is_err());
        c.iss = ISSUER.into();
        c.exp = now();
        assert!(validate(&c, "issued-test", "test-nonce").is_err());
    }

    #[test]
    fn loopback_is_exact_and_new_and_returning_registrations_cannot_mix() {
        let parse = |s: &str, client| callback(s, "ok", client);
        assert!(parse("/callback?state=ok&code=x", None).is_none());
        assert!(parse("/auth/callback?state=wrong&code=x", None).is_none());
        assert!(parse("/auth/callback?state=ok&state=wrong&code=x", None).is_none());
        assert!(parse("/auth/callback?state=ok&error=access_denied", None).unwrap().is_err());
        assert!(parse("/auth/callback?state=ok&code=x", None).unwrap().is_err());
        assert!(parse("/auth/callback?state=ok&code=x&client_id=b", Some("a")).unwrap().is_err());
        assert_eq!(
            parse("/auth/callback?state=ok&code=x", Some("a")).unwrap().unwrap(),
            ("x".into(), "a".into())
        );
    }

    #[tokio::test]
    async fn browser_callback_exchanges_the_issued_client_and_validates_identity() {
        let mut login = Login::new("urn:uuid:local", None).unwrap();
        assert_eq!(login.url.host_str(), Some("auth.openai.com"));
        assert!(login.browser_url().contains("client_id=dynamic_agent_client"));
        assert!(login.browser_url().contains("agent_name_hint=WackCode"));
        assert!(!login.browser_url().contains(&login.verifier));
        login.nonce = "test-nonce".into();
        let body = json!({"access_token":"access","refresh_token":"refresh","scope":DIRECT,"token_type":"Bearer","expires_in":3600,"id_token":SIGNED});
        let (exchange, sent) = super::super::tests::reply(200, body).await;
        let (jwks, _) = super::super::tests::reply(200, keys()).await;
        let callback = format!("{}?code=test-code&state={}&client_id=issued-test", login.redirect, login.state);
        let verifier = login.verifier.clone();
        let redirect = login.redirect.clone();
        let client = http().unwrap();
        let (result, browser) = tokio::join!(login.run(&exchange, &jwks), client.get(callback).send());
        assert!(browser.unwrap().status().is_success());
        let verified = result.unwrap();
        assert_eq!(verified.account.subject, "test-user");
        assert_eq!(verified.account.status(), Status::Connected);
        let body = sent.await.unwrap();
        let form = url::form_urlencoded::parse(body.as_bytes()).collect::<std::collections::HashMap<_, _>>();
        assert_eq!(form["redirect_uri"], redirect);
        assert_eq!(form["code_verifier"], verifier);
        assert_eq!(form["client_id"], "issued-test");
        assert_eq!(form["resource"], CHATGPT_API);
        assert!(!form.contains_key("client_secret"));
    }

    #[tokio::test(start_paused = true)]
    async fn timeout_drops_the_listener() {
        let login = Login::new("host", None).unwrap();
        let addr = login.listener.local_addr().unwrap();
        assert!(login.finish().await.is_err());
        assert!(std::net::TcpListener::bind(addr).is_ok());
    }
}
