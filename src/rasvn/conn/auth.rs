use super::*;

use base64::{Engine, engine::general_purpose::STANDARD};

type BuiltinMechanism = (&'static str, Option<Vec<u8>>);

enum Challenge {
    Step(Vec<u8>),
    Success(Option<Vec<u8>>),
    Failure(String),
}

impl Challenge {
    fn parse(item: SvnItem) -> Result<Self, SvnError> {
        let SvnItem::List(parts) = item else {
            return Err(SvnError::Protocol("auth challenge not a list".into()));
        };
        let mut parts = parts.into_iter();
        let (Some(SvnItem::Word(kind)), Some(SvnItem::List(args))) = (parts.next(), parts.next())
        else {
            return Err(SvnError::Protocol("invalid auth challenge".into()));
        };
        match (kind.as_str(), args.into_iter().next()) {
            ("step", Some(SvnItem::String(token))) => Ok(Self::Step(token)),
            ("success", None) => Ok(Self::Success(None)),
            ("success", Some(SvnItem::String(token))) => Ok(Self::Success(Some(token))),
            ("failure", Some(SvnItem::String(message))) => Ok(Self::Failure(
                String::from_utf8_lossy(&message).into_owned(),
            )),
            _ => Err(SvnError::Protocol(format!(
                "invalid auth challenge: {kind}"
            ))),
        }
    }
}

impl RaSvnConnection {
    pub(crate) async fn handle_auth_request(&mut self) -> Result<(), SvnError> {
        let request = self.read_command_response().await?;
        let [mechs, SvnItem::String(realm), ..] = request.success_params("auth-request")? else {
            return Err(SvnError::Protocol("invalid auth request".into()));
        };
        let mut mechs = parse_word_list(mechs, "auth mechanisms")?;
        if mechs.is_empty() {
            return Ok(());
        }
        debug!(realm = %String::from_utf8_lossy(realm), ?mechs, "server requires authentication");

        let mut last_error = SvnError::AuthUnavailable;
        for (mech, initial) in self.select_mechs(&mechs) {
            debug!(mech, "trying auth mechanism");
            self.send_auth_response(mech, initial).await?;
            loop {
                match Challenge::parse(self.read_item().await?)? {
                    Challenge::Step(token) => {
                        let reply = self.auth_step_reply(mech, &token)?;
                        self.write_item(&SvnItem::String(reply)).await?;
                    }
                    Challenge::Success(token) => return check_success_data(token),
                    Challenge::Failure(message) => {
                        debug!(mech, %message, "auth mechanism failed");
                        // Never retry the same rejected mechanism through Cyrus.
                        mechs.retain(|offered| offered != mech);
                        last_error = SvnError::AuthFailed(message);
                        break;
                    }
                }
            }
        }

        #[cfg(feature = "cyrus-sasl")]
        if !mechs.is_empty() {
            match self.authenticate_cyrus(&mechs).await {
                Err(SvnError::AuthUnavailable) => {}
                result => return result,
            }
        }
        Err(last_error)
    }

    async fn send_auth_response(
        &mut self,
        mech: &str,
        initial: Option<Vec<u8>>,
    ) -> Result<(), SvnError> {
        // svnserve decodes every initial response as Base64. Only subsequent
        // CRAM-MD5 challenges and replies are sent as raw bytes.
        let tokens = initial
            .into_iter()
            .map(|token| SvnItem::String(STANDARD.encode(token).into_bytes()))
            .collect();
        self.write_item(&SvnItem::List(vec![
            SvnItem::Word(mech.to_owned()),
            SvnItem::List(tokens),
        ]))
        .await
    }

    #[cfg(feature = "cyrus-sasl")]
    async fn authenticate_cyrus(&mut self, mechs: &[String]) -> Result<(), SvnError> {
        let mut sasl = CyrusSasl::new(
            &self.host,
            self.username.as_deref(),
            self.password.as_deref(),
            self.is_tunneled,
            self.local_addrport.as_deref(),
            self.remote_addrport.as_deref(),
        )?;

        let (mech, initial, mut status) = sasl.client_start(mechs)?;
        let initial = initial.or_else(|| (mech == "EXTERNAL").then(Vec::new));
        self.send_auth_response(&mech, initial).await?;

        loop {
            let challenge = Challenge::parse(self.read_item().await?)?;
            let (token, is_final) = match (status, challenge) {
                (_, Challenge::Failure(message)) => return Err(SvnError::AuthFailed(message)),
                (SaslStatus::Complete, Challenge::Success(token)) => {
                    check_success_data(token)?;
                    break;
                }
                (SaslStatus::Continue, Challenge::Step(token)) => (token, false),
                (SaslStatus::Continue, Challenge::Success(Some(token))) => (token, true),
                _ => return Err(SvnError::Protocol("unexpected SASL challenge".into())),
            };

            let token = decode_sasl_token(&mech, token)?;
            let (reply, next) = sasl.client_step(token)?;
            status = next;
            if is_final {
                // Success data completes the exchange without a client response.
                if status != SaslStatus::Complete {
                    return Err(SvnError::Protocol("incomplete SASL negotiation".into()));
                }
                break;
            }

            let reply = if mech == "CRAM-MD5" {
                reply
            } else {
                STANDARD.encode(reply).into_bytes()
            };
            self.write_item(&SvnItem::String(reply)).await?;
        }

        // A later auth request runs inside the existing security layer.
        if self.sasl.is_none()
            && let Some(layer) = sasl.into_security_layer()?
        {
            self.enable_security_layer(layer)?;
        }
        Ok(())
    }

    pub(super) fn select_mechs(&self, mechs: &[String]) -> Vec<BuiltinMechanism> {
        let offered = |name: &str| mechs.iter().any(|m| m == name);
        let mut choices = Vec::new();
        if self.is_tunneled && offered("EXTERNAL") {
            choices.push(("EXTERNAL", Some(Vec::new())));
        }

        if let (Some(user), Some(pass)) = (self.username.as_deref(), self.password.as_deref())
            && !user.trim().is_empty()
        {
            if offered("CRAM-MD5") {
                choices.push(("CRAM-MD5", None));
            }
            if offered("PLAIN") {
                let mut token = Vec::with_capacity(user.len() + pass.len() + 2);
                token.push(0);
                token.extend_from_slice(user.as_bytes());
                token.push(0);
                token.extend_from_slice(pass.as_bytes());
                choices.push(("PLAIN", Some(token)));
            }
        }
        if offered("ANONYMOUS") {
            choices.push(("ANONYMOUS", Some(Vec::new())));
        }
        if choices.is_empty() && offered("EXTERNAL") {
            choices.push(("EXTERNAL", Some(Vec::new())));
        }
        choices
    }

    pub(super) fn auth_step_reply(
        &self,
        mech: &str,
        challenge: &[u8],
    ) -> Result<Vec<u8>, SvnError> {
        if mech != "CRAM-MD5" {
            return Err(SvnError::Protocol(format!(
                "unexpected auth step for {mech}"
            )));
        }
        let user = self
            .username
            .as_deref()
            .ok_or_else(|| SvnError::AuthFailed("missing username".into()))?;
        let pass = self
            .password
            .as_deref()
            .ok_or_else(|| SvnError::AuthFailed("missing password".into()))?;
        let mut mac = Hmac::<Md5>::new_from_slice(pass.as_bytes())
            .map_err(|_| SvnError::Protocol("failed to create HMAC-MD5".into()))?;
        mac.update(challenge);
        let hex = hex::encode(mac.finalize().into_bytes());
        Ok(format!("{user} {hex}").into_bytes())
    }
}

// A mechanism which has already finished cannot process further challenge data.
fn check_success_data(token: Option<Vec<u8>>) -> Result<(), SvnError> {
    if token.is_some_and(|bytes| !bytes.is_empty()) {
        return Err(SvnError::Protocol(
            "unexpected authentication success data".into(),
        ));
    }
    Ok(())
}

#[cfg(feature = "cyrus-sasl")]
fn decode_sasl_token(mech: &str, mut token: Vec<u8>) -> Result<Vec<u8>, SvnError> {
    if mech == "CRAM-MD5" {
        return Ok(token);
    }
    // svnserve wraps Base64 at 76 columns and also terminates short tokens with LF.
    token.retain(|b| !matches!(b, b'\r' | b'\n'));
    STANDARD
        .decode(token)
        .map_err(|_| SvnError::Protocol("invalid base64 SASL token".into()))
}

#[cfg(all(test, feature = "cyrus-sasl"))]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    #[test]
    fn decodes_wrapped_base64_and_short_tokens_with_a_trailing_newline() {
        for ending in ["\n", "\r\n"] {
            let short = format!("/w=={ending}");
            assert_eq!(
                decode_sasl_token("GSSAPI", short.into_bytes()).unwrap(),
                [0xff]
            );

            let wrapped = format!("{}{ending}AA=={ending}", "A".repeat(76));
            assert_eq!(
                decode_sasl_token("GSSAPI", wrapped.into_bytes()).unwrap(),
                [0; 58]
            );
        }
    }

    #[test]
    fn rejects_invalid_base64_instead_of_stripping_arbitrary_whitespace() {
        for invalid in ["Y WJj", "Y\tWJj", "Y\u{a0}WJj", "YW@j", "YQ=\n"] {
            assert!(matches!(
                decode_sasl_token("GSSAPI", invalid.as_bytes().to_vec()),
                Err(SvnError::Protocol(_))
            ));
        }
    }

    #[test]
    fn cram_md5_preserves_raw_bytes() {
        let challenge = b"\xff \t<123@svn>\r\n";
        assert_eq!(
            decode_sasl_token("CRAM-MD5", challenge.to_vec()).unwrap(),
            challenge
        );
    }
}
