use super::{Deserialize, PathBuf, SecretSource, SecretString};

#[derive(Debug, Clone, Copy, Default, PartialEq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SmtpTlsMode {
    #[default]
    Starttls,
    Tls,
    None,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawEmail {
    pub smtp_host: String,
    #[serde(default)]
    pub smtp_port: Option<u16>,
    #[serde(default)]
    pub tls: SmtpTlsMode,
    pub username: Option<String>,
    pub password: Option<SecretString>,
    pub password_env: Option<String>,
    pub password_file: Option<PathBuf>,
    pub from: String,
    pub to: Vec<String>,
    #[serde(default = "prefix")]
    pub subject_prefix: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(from = "RawEmail", deny_unknown_fields)]
pub struct EmailConfig {
    pub smtp_host: String,
    pub smtp_port: u16,
    pub tls: SmtpTlsMode,
    pub username: Option<String>,
    pub password: Option<SecretString>,
    pub password_env: Option<String>,
    pub password_file: Option<PathBuf>,
    pub from: String,
    pub to: Vec<String>,
    pub subject_prefix: String,
}
impl From<RawEmail> for EmailConfig {
    fn from(v: RawEmail) -> Self {
        Self {
            smtp_host: v.smtp_host,
            smtp_port: v.smtp_port.unwrap_or(match v.tls {
                SmtpTlsMode::Starttls => 587,
                SmtpTlsMode::Tls => 465,
                SmtpTlsMode::None => 25,
            }),
            tls: v.tls,
            username: v.username,
            password: v.password,
            password_env: v.password_env,
            password_file: v.password_file,
            from: v.from,
            to: v.to,
            subject_prefix: v.subject_prefix,
        }
    }
}

fn prefix() -> String {
    "[OpenKKM Парк]".into()
}

fn address(s: &str) -> bool {
    let Some((local, domain)) = s.split_once('@') else {
        return false;
    };
    s.len() <= 254
        && (1..=64).contains(&local.len())
        && !local.starts_with('.')
        && !local.ends_with('.')
        && !local.contains("..")
        && local
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b".!#$%&'*+-/=?^_{}|~".contains(&b))
        && domain.split('.').all(|label| {
            (1..=63).contains(&label.len())
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        })
}

impl EmailConfig {
    pub fn password_source(&self) -> SecretSource<'_> {
        SecretSource {
            name: "email.password",
            plain: self.password.as_ref(),
            env: self.password_env.as_deref(),
            file: self.password_file.as_deref(),
        }
    }

    pub(super) fn validate(&self, insecure: bool) -> Result<(), String> {
        if self.tls == SmtpTlsMode::None && !insecure {
            return Err("[notify.email] без TLS требуется allow_insecure_http = true".into());
        }
        let invalid = |s: &str| s.chars().any(char::is_control);
        if self.smtp_host.is_empty()
            || self.smtp_host.chars().any(char::is_whitespace)
            || invalid(&self.smtp_host)
            || self.smtp_port == 0
            || invalid(&self.subject_prefix)
            || self
                .username
                .as_deref()
                .is_some_and(|s| s.trim().is_empty() || invalid(s))
            || self
                .password_env
                .as_deref()
                .is_some_and(|s| s.is_empty() || invalid(s))
            || self
                .password_file
                .as_ref()
                .is_some_and(|p| invalid(&p.to_string_lossy()))
            || self
                .password
                .as_ref()
                .is_some_and(|p| invalid(p.expose()) || p.expose().trim().is_empty())
            || !address(&self.from)
            || !(1..=20).contains(&self.to.len())
            || !self.to.iter().all(|s| address(s))
        {
            return Err(
                "[notify.email] проверьте адреса, порт и отсутствие управляющих символов".into(),
            );
        }
        let source = self.password_source();
        source.validate(self.username.is_some())?;
        if self.username.is_none() && source.count() != 0 {
            return Err("[notify.email] для пароля требуется username".into());
        }
        Ok(())
    }
}
