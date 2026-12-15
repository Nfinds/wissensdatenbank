//! Verdacht auf Geheimnisse (Vertrag §13.9): Zeile und Klasse, nie der Wert.
//!
//! Bewusst präzise gefasst, damit Warnungen und Schreib-Gates ernst genommen werden:
//! - private Schlüssel (PEM-Blöcke, Age `AGE-SECRET-KEY-1`)
//! - 40+ feste API-/Token-Präfixe via `LazyLock<AhoCorasick>` (OpenAI, Anthropic, OpenRouter,
//!   Stripe, AWS, GitHub, GitLab, Slack, Google, HuggingFace, npm, PyPI, SendGrid, Resend,
//!   Supabase, Groq, xAI, Perplexity, Replicate, Telegram-Bot-Token)
//! - Webhook-URLs (Slack, Discord)
//! - DB-/Basic-Auth-URLs mit echten Zugangsdaten (Platzhalter ausgeschlossen)
//! - JWT (`eyJ…`, ab 8 Zeichen pro Segment)
//! - `Authorization: Bearer <Token>` (Platzhalter ausgeschlossen)
//! - Zuweisungen an explizite Geheimnis-Schlüsselnamen (inkl. zusammengesetzter Suffixe und
//!   zitierter Passphrasen; harmlose Technik-Schlüssel wie `primary_key`, `cache_key`,
//!   `public_key`, `bypass*` explizit ausgeschlossen)
//!
//! Nicht gemeldet werden lange Hex-Ketten (Prüfsummen/Commits) und E-Mail-Adressen.

use std::sync::LazyLock;

use aho_corasick::AhoCorasick;

/// Klassen in fester Prioritätsreihenfolge (für Doku, Gate und Tests).
pub const CLASSES: [&str; 7] = [
    "private-key",
    "api-key",
    "webhook",
    "auth-url",
    "jwt",
    "bearer-token",
    "password-assign",
];

/// Alle Verdachtsstellen eines Textes: (1-basierte Zeile, Klasse). Höchstens eine je Zeile.
/// Der gefundene Wert wird niemals zurückgegeben oder zwischengespeichert.
pub fn scan(text: &str) -> Vec<(u32, &'static str)> {
    let mut out = Vec::new();
    for (i, line) in text.split('\n').enumerate() {
        if let Some(c) = classify_line(line) {
            out.push((i as u32 + 1, c));
        }
    }
    out
}

/// Klasse einer Zeile oder `None`.
pub fn classify_line(line: &str) -> Option<&'static str> {
    let line = line.strip_suffix('\r').unwrap_or(line);
    if let Some(cls) = classify_prefix_secrets(line) {
        return Some(cls);
    }
    if has_auth_url(line) {
        return Some("auth-url");
    }
    if has_jwt(line) {
        return Some("jwt");
    }
    if has_bearer_token(line) {
        return Some("bearer-token");
    }
    if has_password_assign(line) {
        return Some("password-assign");
    }
    None
}

// ---------------- Zeichen- & Entropie-Helfer ----------------

fn is_key_char(c: u8) -> bool {
    c.is_ascii_alphanumeric() || c == b'_' || c == b'-'
}

fn is_alnum_or_underscore(c: u8) -> bool {
    c.is_ascii_alphanumeric() || c == b'_'
}

fn is_aws_char(c: u8) -> bool {
    c.is_ascii_uppercase() || c.is_ascii_digit()
}

fn is_b64_key_char(c: u8) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, b'+' | b'/' | b'=' | b'_' | b'-')
}

fn is_dot_key_char(c: u8) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-' | b'.')
}

/// Länge der Folge passender ASCII-Bytes ab `i`.
fn run_len(b: &[u8], i: usize, ok: impl Fn(u8) -> bool) -> usize {
    b[i.min(b.len())..].iter().take_while(|&&c| ok(c)).count()
}

/// Wortanfang: davor kein Schlüsselzeichen.
fn at_word_start(b: &[u8], i: usize) -> bool {
    i == 0 || !is_key_char(b[i - 1])
}

/// Wortende: danach kein Schlüsselzeichen.
fn at_word_end(b: &[u8], end: usize) -> bool {
    end >= b.len() || !is_key_char(b[end])
}

/// Echter Schlüssel mischt Buchstaben und Ziffern; `sk-xxxxxxxx…` oder reine Wörter nicht.
fn mixed(s: &[u8]) -> bool {
    s.iter().any(u8::is_ascii_digit) && s.iter().any(u8::is_ascii_alphabetic)
}

fn has_upper_and_lower(s: &[u8]) -> bool {
    s.iter().any(u8::is_ascii_uppercase) && s.iter().any(u8::is_ascii_lowercase)
}

/// Anzahl verschiedener ASCII-Bytes (niedrige Vielfalt entlarvt `0000…000a` / `aaaa…aaa1`).
fn distinct_ascii(s: &[u8]) -> usize {
    let mut seen = [0u64; 2];
    for &c in s {
        if c < 128 {
            seen[(c >> 6) as usize] |= 1u64 << (c & 63);
        }
    }
    (seen[0].count_ones() + seen[1].count_ones()) as usize
}

/// ASCII-Substringsuche ohne Allokation (Groß-/Kleinschreibung ignoriert, `needle` muss lowercase sein).
fn contains_ascii_ci(haystack: &[u8], needle: &[u8]) -> bool {
    if needle.is_empty() || haystack.len() < needle.len() {
        return false;
    }
    haystack.windows(needle.len()).any(|w| {
        w.iter()
            .zip(needle)
            .all(|(&a, &b)| a.to_ascii_lowercase() == b)
    })
}

fn is_obvious_token_placeholder(rest: &[u8]) -> bool {
    contains_ascii_ci(rest, b"placeholder")
        || contains_ascii_ci(rest, b"changeme")
        || contains_ascii_ci(rest, b"xxxx")
        || rest.windows(3).any(|w| w == b"***" || w == b"...")
}

// ---------------- 1. Präfix- & Muster-Scanner (Aho-Corasick) ----------------

#[derive(Clone, Copy)]
enum Charset {
    Key,
    Alnum,
    AlnumUnderscore,
    AwsUpper,
    Base64Key,
    DotKey,
}

impl Charset {
    fn matcher(self) -> fn(u8) -> bool {
        match self {
            Self::Key => is_key_char,
            Self::Alnum => |c| c.is_ascii_alphanumeric(),
            Self::AlnumUnderscore => is_alnum_or_underscore,
            Self::AwsUpper => is_aws_char,
            Self::Base64Key => is_b64_key_char,
            Self::DotKey => is_dot_key_char,
        }
    }
}

#[derive(Clone, Copy)]
enum PrefixKind {
    PemPrivateKey,
    AgeSecretKey,
    Token {
        min: usize,
        charset: Charset,
        exact: bool,
        allow_mixed_case_only: bool,
        max_underscores: Option<usize>,
        require_upper_lower_digit: bool,
    },
    SendGrid,
    TelegramBot,
    SlackWebhook,
    DiscordWebhook,
}

struct PrefixRule {
    prefix: &'static str,
    kind: PrefixKind,
}

const fn tok(prefix: &'static str, min: usize, charset: Charset) -> PrefixRule {
    PrefixRule {
        prefix,
        kind: PrefixKind::Token {
            min,
            charset,
            exact: false,
            allow_mixed_case_only: false,
            max_underscores: None,
            require_upper_lower_digit: false,
        },
    }
}

const fn aws(prefix: &'static str) -> PrefixRule {
    PrefixRule {
        prefix,
        kind: PrefixKind::Token {
            min: 16,
            charset: Charset::AwsUpper,
            exact: true,
            allow_mixed_case_only: false,
            max_underscores: None,
            require_upper_lower_digit: false,
        },
    }
}

/// 44 Präfixe in einem einzigen `AhoCorasick`-Automaten (Standard-Matching + overlapping iter,
/// damit kurze Präfixe wie `sk-` längere wie `sk-proj-` / `sk-ant-` / `sk-or-v1-` nie verdecken).
const PREFIX_RULES: &[PrefixRule] = &[
    // Private Schlüssel
    PrefixRule { prefix: "-----BEGIN ", kind: PrefixKind::PemPrivateKey },
    PrefixRule { prefix: "AGE-SECRET-KEY-1", kind: PrefixKind::AgeSecretKey },
    // OpenAI
    tok("sk-proj-", 20, Charset::Key),
    tok("sk-svcacct-", 20, Charset::Key),
    tok("sk-admin-", 20, Charset::Key),
    tok("sk-live-", 20, Charset::Key),
    tok("sk-", 32, Charset::Alnum),
    // Anthropic & OpenRouter
    tok("sk-ant-", 20, Charset::Key),
    tok("sk-or-v1-", 20, Charset::Key),
    // Stripe
    tok("sk_live_", 20, Charset::Alnum),
    tok("rk_live_", 20, Charset::Alnum),
    tok("whsec_", 20, Charset::Base64Key),
    // AWS
    aws("AKIA"),
    aws("ASIA"),
    // GitHub
    tok("ghp_", 30, Charset::Alnum),
    tok("gho_", 30, Charset::Alnum),
    tok("ghu_", 30, Charset::Alnum),
    tok("ghs_", 30, Charset::Alnum),
    tok("ghr_", 30, Charset::Alnum),
    tok("github_pat_", 40, Charset::AlnumUnderscore),
    // GitLab
    tok("glpat-", 20, Charset::Key),
    tok("glrt-", 20, Charset::Key),
    tok("glcbt-", 20, Charset::Key),
    // Slack Tokens & Webhook
    tok("xoxb-", 20, Charset::Key),
    tok("xoxp-", 20, Charset::Key),
    tok("xoxa-", 20, Charset::Key),
    tok("xoxr-", 20, Charset::Key),
    tok("xapp-", 20, Charset::Key),
    PrefixRule { prefix: "https://hooks.slack.com/services/", kind: PrefixKind::SlackWebhook },
    // Discord Webhooks
    PrefixRule { prefix: "https://discord.com/api/webhooks/", kind: PrefixKind::DiscordWebhook },
    PrefixRule { prefix: "https://discordapp.com/api/webhooks/", kind: PrefixKind::DiscordWebhook },
    // Google
    tok("AIza", 35, Charset::Key),
    tok("ya29.", 20, Charset::DotKey),
    // HuggingFace (echte Tokens können rein alphabetisch gemischt-case sein)
    PrefixRule {
        prefix: "hf_",
        kind: PrefixKind::Token {
            min: 24,
            charset: Charset::Alnum,
            exact: false,
            allow_mixed_case_only: true,
            max_underscores: None,
            require_upper_lower_digit: false,
        },
    },
    // npm & PyPI
    tok("npm_", 30, Charset::Alnum),
    tok("pypi-", 20, Charset::Key),
    // SendGrid
    PrefixRule { prefix: "SG.", kind: PrefixKind::SendGrid },
    // Resend (eng gefasst gegen `re_snake_case_2026`-Identifier)
    PrefixRule {
        prefix: "re_",
        kind: PrefixKind::Token {
            min: 24,
            charset: Charset::AlnumUnderscore,
            exact: false,
            allow_mixed_case_only: false,
            max_underscores: Some(1),
            require_upper_lower_digit: true,
        },
    },
    // Supabase
    tok("sbp_", 30, Charset::Alnum),
    tok("sb_secret_", 20, Charset::Key),
    // Groq, xAI, Perplexity, Replicate
    tok("gsk_", 20, Charset::Alnum),
    tok("xai-", 20, Charset::Key),
    tok("pplx-", 20, Charset::Key),
    PrefixRule {
        prefix: "r8_",
        kind: PrefixKind::Token {
            min: 20,
            charset: Charset::Alnum,
            exact: false,
            allow_mixed_case_only: true,
            max_underscores: None,
            require_upper_lower_digit: false,
        },
    },
    // Telegram Bot Token (`<8..11 Ziffern>:AA<33..38 Base64url>`)
    PrefixRule { prefix: ":AA", kind: PrefixKind::TelegramBot },
];

static PREFIX_AC: LazyLock<AhoCorasick> = LazyLock::new(|| {
    let patterns: Vec<&str> = PREFIX_RULES.iter().map(|r| r.prefix).collect();
    AhoCorasick::new(patterns).expect("statische Geheimnis-Präfixe sind gültig")
});

fn classify_prefix_secrets(line: &str) -> Option<&'static str> {
    let b = line.as_bytes();
    let mut best: Option<&'static str> = None;
    for m in PREFIX_AC.find_overlapping_iter(line) {
        let rule = &PREFIX_RULES[m.pattern().as_usize()];
        let cls = match rule.kind {
            PrefixKind::PemPrivateKey => {
                if line[m.end()..].contains("PRIVATE KEY") {
                    Some("private-key")
                } else {
                    None
                }
            }
            PrefixKind::AgeSecretKey => {
                if validate_age_key(b, m.start(), m.end()) {
                    Some("private-key")
                } else {
                    None
                }
            }
            PrefixKind::Token {
                min,
                charset,
                exact,
                allow_mixed_case_only,
                max_underscores,
                require_upper_lower_digit,
            } => {
                if validate_token_prefix(
                    b,
                    m.start(),
                    m.end(),
                    min,
                    charset,
                    exact,
                    allow_mixed_case_only,
                    max_underscores,
                    require_upper_lower_digit,
                ) {
                    Some("api-key")
                } else {
                    None
                }
            }
            PrefixKind::SendGrid => {
                if validate_sendgrid(b, m.start(), m.end()) {
                    Some("api-key")
                } else {
                    None
                }
            }
            PrefixKind::TelegramBot => {
                if validate_telegram_bot(b, m.start()) {
                    Some("api-key")
                } else {
                    None
                }
            }
            PrefixKind::SlackWebhook => {
                if validate_slack_webhook(b, m.start(), m.end()) {
                    Some("webhook")
                } else {
                    None
                }
            }
            PrefixKind::DiscordWebhook => {
                if validate_discord_webhook(b, m.start(), m.end()) {
                    Some("webhook")
                } else {
                    None
                }
            }
        };
        if let Some(c) = cls {
            if c == "private-key" {
                return Some("private-key");
            }
            best = match (best, c) {
                (Some("api-key"), _) => Some("api-key"),
                _ => Some(c),
            };
        }
    }
    best
}

fn validate_age_key(b: &[u8], start: usize, rest: usize) -> bool {
    if !at_word_start(b, start) {
        return false;
    }
    let n = run_len(b, rest, is_aws_char);
    if n < 40 || !at_word_end(b, rest + n) {
        return false;
    }
    let slice = &b[rest..rest + n];
    mixed(slice) && distinct_ascii(slice) >= 6 && !is_obvious_token_placeholder(slice)
}

#[allow(clippy::too_many_arguments)]
fn validate_token_prefix(
    b: &[u8],
    start: usize,
    rest: usize,
    min: usize,
    charset: Charset,
    exact: bool,
    allow_mixed_case_only: bool,
    max_underscores: Option<usize>,
    require_upper_lower_digit: bool,
) -> bool {
    if !at_word_start(b, start) {
        return false;
    }
    let n = run_len(b, rest, charset.matcher());
    let len_ok = if exact {
        n == min && at_word_end(b, rest + n)
    } else {
        n >= min
    };
    if !len_ok {
        return false;
    }
    // Nachlaufenden Satzpunkt bei `ya29.` abschneiden
    let mut slice = &b[rest..rest + n];
    if matches!(charset, Charset::DotKey) {
        while slice.last() == Some(&b'.') {
            slice = &slice[..slice.len() - 1];
        }
        if slice.len() < min {
            return false;
        }
    }
    if let Some(max_u) = max_underscores
        && slice.iter().filter(|&&c| c == b'_').count() > max_u
    {
        return false;
    }
    if is_obvious_token_placeholder(slice) {
        return false;
    }
    let min_distinct = if exact { 5 } else { 6 };
    if distinct_ascii(slice) < min_distinct {
        return false;
    }
    if require_upper_lower_digit {
        return mixed(slice) && has_upper_and_lower(slice);
    }
    if mixed(slice) {
        return true;
    }
    allow_mixed_case_only && has_upper_and_lower(slice) && distinct_ascii(slice) >= 8
}

fn validate_sendgrid(b: &[u8], start: usize, rest: usize) -> bool {
    if !at_word_start(b, start) || (start > 0 && b[start - 1] == b'.') {
        return false;
    }
    let s1 = run_len(b, rest, is_key_char);
    if s1 < 16 || b.get(rest + s1) != Some(&b'.') {
        return false;
    }
    let p2 = rest + s1 + 1;
    let s2 = run_len(b, p2, is_key_char);
    if s2 < 20 {
        return false;
    }
    let full = &b[rest..p2 + s2];
    mixed(full) && distinct_ascii(full) >= 6 && !is_obvious_token_placeholder(full)
}

fn validate_telegram_bot(b: &[u8], colon: usize) -> bool {
    // 8..=11 Ziffern direkt vor `:AA`
    let mut d_start = colon;
    while d_start > 0 && b[d_start - 1].is_ascii_digit() {
        d_start -= 1;
    }
    let digits = colon - d_start;
    if !(8..=11).contains(&digits) || distinct_ascii(&b[d_start..colon]) < 2 {
        return false;
    }
    // Wortgrenze vor den Ziffern oder Telegram-URL-Form `/bot<id>:AA...`
    let before_ok = at_word_start(b, d_start)
        || (d_start >= 3
            && b[d_start - 3..d_start].eq_ignore_ascii_case(b"bot")
            && at_word_start(b, d_start - 3));
    if !before_ok {
        return false;
    }
    let tok_start = colon + 1;
    let tok_len = run_len(b, tok_start, is_key_char);
    if !(33..=40).contains(&tok_len) || !at_word_end(b, tok_start + tok_len) {
        return false;
    }
    let tok = &b[tok_start..tok_start + tok_len];
    (mixed(tok) || has_upper_and_lower(tok))
        && distinct_ascii(tok) >= 8
        && !is_obvious_token_placeholder(tok)
}

fn validate_slack_webhook(b: &[u8], start: usize, rest: usize) -> bool {
    if !at_word_start(b, start) {
        return false;
    }
    let s1 = run_len(b, rest, |c| c.is_ascii_alphanumeric());
    if s1 < 8 || b.get(rest) != Some(&b'T') || b.get(rest + s1) != Some(&b'/') {
        return false;
    }
    let p2 = rest + s1 + 1;
    let s2 = run_len(b, p2, |c| c.is_ascii_alphanumeric());
    if s2 < 8 || b.get(p2) != Some(&b'B') || b.get(p2 + s2) != Some(&b'/') {
        return false;
    }
    let p3 = p2 + s2 + 1;
    let s3 = run_len(b, p3, |c| c.is_ascii_alphanumeric());
    if s3 < 16 {
        return false;
    }
    // Slack-Doku-Beispiel `T00000000/B00000000/XXXX...` ausschließen
    if b[rest + 1..rest + s1].iter().all(|&c| c == b'0')
        || b[p2 + 1..p2 + s2].iter().all(|&c| c == b'0')
    {
        return false;
    }
    let seg3 = &b[p3..p3 + s3];
    (mixed(seg3) || has_upper_and_lower(seg3))
        && distinct_ascii(seg3) >= 6
        && !is_obvious_token_placeholder(seg3)
}

fn validate_discord_webhook(b: &[u8], start: usize, rest: usize) -> bool {
    if !at_word_start(b, start) {
        return false;
    }
    let id_len = run_len(b, rest, |c| c.is_ascii_digit());
    if !(15..=22).contains(&id_len)
        || distinct_ascii(&b[rest..rest + id_len]) < 2
        || b.get(rest + id_len) != Some(&b'/')
    {
        return false;
    }
    let tok_start = rest + id_len + 1;
    let tok_len = run_len(b, tok_start, is_key_char);
    if tok_len < 20 {
        return false;
    }
    let tok = &b[tok_start..tok_start + tok_len];
    (mixed(tok) || has_upper_and_lower(tok))
        && distinct_ascii(tok) >= 6
        && !is_obvious_token_placeholder(tok)
}

// ---------------- 2. DB- & Basic-Auth-URLs ----------------

const URL_SCHEMES: &[&str] = &[
    "postgres://",
    "postgresql://",
    "mysql://",
    "mariadb://",
    "mongodb://",
    "mongodb+srv://",
    "redis://",
    "rediss://",
    "amqp://",
    "amqps://",
    "https://",
    "http://",
];

static URL_SCHEME_AC: LazyLock<AhoCorasick> = LazyLock::new(|| {
    AhoCorasick::builder()
        .ascii_case_insensitive(true)
        .build(URL_SCHEMES)
        .expect("statische URL-Schemata sind gültig")
});

fn has_auth_url(line: &str) -> bool {
    if !line.contains("://") || !line.contains('@') {
        return false;
    }
    let b = line.as_bytes();
    for m in URL_SCHEME_AC.find_overlapping_iter(line) {
        if !at_word_start(b, m.start()) {
            continue;
        }
        let auth_start = m.end();
        let mut auth_end = auth_start;
        while auth_end < b.len()
            && !matches!(
                b[auth_end],
                b'/' | b'?' | b'#' | b' ' | b'\t' | b'"' | b'\'' | b'`' | b')' | b']' | b'>'
            )
        {
            auth_end += 1;
        }
        let authority = &line[auth_start..auth_end];
        let Some((userinfo, hostport)) = authority.rsplit_once('@') else {
            continue;
        };
        let Some((user, pass)) = userinfo.split_once(':') else {
            continue;
        };
        if is_real_url_credential(user, pass, hostport) {
            return true;
        }
    }
    false
}

fn extract_host(hostport: &str) -> &str {
    if let Some(rest) = hostport.strip_prefix('[') {
        rest.split_once(']').map_or(hostport, |(h, _)| h)
    } else {
        hostport.split_once(':').map_or(hostport, |(h, _)| h)
    }
}

fn is_real_url_credential(user: &str, pass: &str, hostport: &str) -> bool {
    if pass.len() < 6 {
        return false;
    }
    let host = extract_host(hostport);
    if host.is_empty()
        || host.starts_with(['<', '$', '{', '[', '%'])
        || host.contains("...")
        || host.contains('…')
    {
        return false;
    }
    let host_l = host.to_ascii_lowercase();
    if matches!(host_l.as_str(), "example.com" | "example.org" | "example.net" | "example")
        || host_l.ends_with(".example.com")
        || host_l.ends_with(".example.org")
        || host_l.ends_with(".example.net")
        || host_l.ends_with(".example")
        || host_l.contains("placeholder")
    {
        return false;
    }
    if user.starts_with(['<', '$', '%', '{', '[', '('])
        || user.ends_with(['>', '}', ']'])
        || pass.starts_with(['<', '$', '%', '{', '[', '('])
        || pass.ends_with(['>', '}', ']'])
    {
        return false;
    }
    let user_l = user.to_ascii_lowercase();
    let pass_l = pass.to_ascii_lowercase();
    if !user_l.is_empty() && user_l == pass_l {
        return false;
    }
    let placeholder_frag = [
        "***",
        "...",
        "…",
        "xxx",
        "placeholder",
        "changeme",
        "change_me",
        "change-me",
        "example",
        "beispiel",
        "your_",
        "your-",
        "yourpass",
        "dein",
        "replace",
        "dummy",
        "redact",
        "fake",
        "sample",
    ];
    if placeholder_frag.iter().any(|p| pass_l.contains(p) || user_l.contains(p)) {
        return false;
    }
    let dummy_passes = [
        "password",
        "passwort",
        "passwd",
        "secret",
        "mysecret",
        "my_secret",
        "mypassword",
        "my_password",
        "secretpassword",
        "testpass",
        "testpassword",
        "postgres",
        "postgresql",
        "mysql",
        "mariadb",
        "mongodb",
        "redis",
        "rabbitmq",
        "admin123",
        "password123",
        "secret123",
        "123456",
        "12345678",
        "qwerty",
        "letmein",
        "welcome",
        "default",
        "apikey",
        "api_key",
        "access_token",
    ];
    if dummy_passes.contains(&pass_l.as_str()) {
        return false;
    }
    if distinct_ascii(pass.as_bytes()) < 4 {
        return false;
    }
    // Auf `localhost` nur starke, nicht-triviale Zugangsdaten melden (nie lokale Dev-Defaults).
    let is_local = matches!(
        host_l.as_str(),
        "localhost" | "127.0.0.1" | "::1" | "0.0.0.0" | "host.docker.internal"
    );
    if is_local {
        if pass.len() < 12
            || pass_l.contains("local")
            || pass_l.contains("dev")
            || pass_l.contains("test")
            || pass_l.contains("pass")
            || pass_l.contains("demo")
        {
            return false;
        }
        return mixed(pass.as_bytes());
    }
    let has_letter = pass.bytes().any(|c| c.is_ascii_alphabetic());
    let has_non_alpha = pass
        .bytes()
        .any(|c| c.is_ascii_digit() || (c.is_ascii_punctuation() && c != b'.' && c != b'-' && c != b'_'));
    has_letter && (has_non_alpha || (pass.len() >= 12 && has_upper_and_lower(pass.as_bytes())))
}

// ---------------- 3. JWT (ab 8 Zeichen je Segment) ----------------

fn has_jwt(line: &str) -> bool {
    let b = line.as_bytes();
    let mut from = 0;
    while let Some(pos) = line[from..].find("eyJ") {
        let i = from + pos;
        if at_word_start(b, i) {
            let seg = |s: usize| run_len(b, s, is_key_char);
            let a = seg(i);
            if a >= 8 && b.get(i + a) == Some(&b'.') {
                let p2 = i + a + 1;
                let c = seg(p2);
                if c >= 8 && b.get(p2 + c) == Some(&b'.') {
                    let p3 = p2 + c + 1;
                    let d = seg(p3);
                    if d >= 8 && is_real_jwt_signature(&b[p3..p3 + d]) {
                        return true;
                    }
                }
            }
        }
        from = i + 3;
    }
    false
}

fn is_real_jwt_signature(sig: &[u8]) -> bool {
    if distinct_ascii(sig) < 4 || is_obvious_token_placeholder(sig) {
        return false;
    }
    if sig.eq_ignore_ascii_case(b"signature")
        || sig.eq_ignore_ascii_case(b"your_signature")
        || sig.eq_ignore_ascii_case(b"example_sig")
    {
        return false;
    }
    true
}

// ---------------- 4. Authorization: Bearer <Token> ----------------

static AUTH_HEADER_AC: LazyLock<AhoCorasick> = LazyLock::new(|| {
    AhoCorasick::builder()
        .ascii_case_insensitive(true)
        .build(["authorization"])
        .expect("statisches Header-Muster ist gültig")
});

fn has_bearer_token(line: &str) -> bool {
    let b = line.as_bytes();
    for m in AUTH_HEADER_AC.find_iter(line) {
        if m.start() > 0 && b[m.start() - 1].is_ascii_alphanumeric() {
            continue;
        }
        let mut j = m.end();
        while j < b.len() && matches!(b[j], b'"' | b'\'' | b'`' | b']' | b' ' | b'\t') {
            j += 1;
        }
        let Some(&sep) = b.get(j) else {
            continue;
        };
        if !matches!(sep, b':' | b'=') {
            continue;
        }
        if sep == b'=' && b.get(j + 1) == Some(&b'=') {
            continue;
        }
        j += 1;
        while j < b.len() && matches!(b[j], b' ' | b'\t' | b'"' | b'\'' | b'`') {
            j += 1;
        }
        if j + 6 >= b.len() || !b[j..j + 6].eq_ignore_ascii_case(b"bearer") {
            continue;
        }
        j += 6;
        if !matches!(b.get(j), Some(b' ' | b'\t')) {
            continue;
        }
        while j < b.len() && matches!(b[j], b' ' | b'\t') {
            j += 1;
        }
        let tok_start = j;
        while j < b.len()
            && !b[j].is_ascii_whitespace()
            && !matches!(b[j], b'"' | b'\'' | b'`' | b',' | b';' | b')' | b']' | b'}')
        {
            j += 1;
        }
        let tok = &line[tok_start..j];
        if is_real_bearer_token(tok) {
            return true;
        }
    }
    false
}

fn is_real_bearer_token(tok: &str) -> bool {
    if tok.len() < 16 {
        return false;
    }
    if tok.starts_with(['<', '$', '%', '{', '[', '(', '*', '.']) {
        return false;
    }
    if !tok.bytes().all(|c| {
        c.is_ascii_alphanumeric() || matches!(c, b'.' | b'_' | b'~' | b'+' | b'/' | b'-' | b'=')
    }) {
        return false;
    }
    let l = tok.to_ascii_lowercase();
    if l.starts_with("http")
        || l.starts_with("test")
        || l.starts_with("your")
        || l.starts_with("dein")
        || l.contains("...")
        || l.contains("***")
        || l.contains("xxx")
        || l.contains("example")
        || l.contains("beispiel")
        || l.contains("placeholder")
        || l.contains("changeme")
        || l.contains("dummy")
        || l.contains("fake")
        || l.contains("sample")
        || l.contains("redact")
        || l.contains("_test")
        || l.contains("-test")
        || l.contains("_token")
        || l.contains("-token")
        || l.contains("token_")
        || l.contains("token-")
    {
        return false;
    }
    if is_kebab_identifier(tok) || is_env_var_name(tok) {
        return false;
    }
    let tb = tok.as_bytes();
    if distinct_ascii(tb) < 6 {
        return false;
    }
    mixed(tb) || (tb.len() >= 24 && has_upper_and_lower(tb) && distinct_ascii(tb) >= 8)
}

// ---------------- 5. Zuweisungen an Geheimnis-Schlüsselnamen ----------------

fn has_password_assign(line: &str) -> bool {
    if !line.contains('=') && !line.contains(':') {
        return false;
    }
    let b = line.as_bytes();
    for (sep, &ch) in b.iter().enumerate() {
        if ch != b'=' && ch != b':' {
            continue;
        }
        // Vergleiche, Pfeile, Pfad-Trenner (`::`) und URL-Schemata (`://`) überspringen
        if ch == b'=' {
            if b.get(sep + 1).is_some_and(|&n| n == b'=' || n == b'>') {
                continue;
            }
            if sep > 0 && matches!(b[sep - 1], b'=' | b'!' | b'<' | b'>') {
                continue;
            }
        } else {
            if b.get(sep + 1) == Some(&b':') || (sep > 0 && b[sep - 1] == b':') {
                continue;
            }
            if b.get(sep + 1) == Some(&b'/') && b.get(sep + 2) == Some(&b'/') {
                continue;
            }
        }

        // Schlüsselname links vom Trenner extrahieren
        let mut k_end = sep;
        while k_end > 0 && matches!(b[k_end - 1], b' ' | b'\t' | b'"' | b'\'' | b'`' | b'*') {
            k_end -= 1;
        }
        let mut k_start = k_end;
        while k_start > 0 && is_key_char(b[k_start - 1]) {
            k_start -= 1;
        }
        if k_start == k_end {
            continue;
        }
        // Schutz gegen AWS-ARNs (`arn:aws:secretsmanager:...:secret:name`)
        let mut before = k_start;
        while before > 0 && matches!(b[before - 1], b'"' | b'\'' | b'`' | b'*') {
            before -= 1;
        }
        if before > 0 && b[before - 1] == b':' {
            continue;
        }

        let Some(key_kind) = classify_secret_key(&line[k_start..k_end]) else {
            continue;
        };

        // Wert rechts vom Trenner auslesen
        let mut v_start = sep + 1;
        while v_start < b.len() && matches!(b[v_start], b' ' | b'\t') {
            v_start += 1;
        }
        if v_start >= b.len() {
            continue;
        }

        match b[v_start] {
            b'"' | b'\'' => {
                let quote = b[v_start] as char;
                if let Some(inner) = extract_quoted(&line[v_start + 1..], quote) {
                    if inner.contains(' ') {
                        if matches!(key_kind, SecretKeyKind::PasswordOrSecret)
                            && is_quoted_passphrase(inner)
                        {
                            return true;
                        }
                    } else if is_real_value(inner, true) {
                        return true;
                    }
                    continue;
                }
                // Unclosed quote: wie unquoted prüfen
                let raw = extract_unquoted(&line[v_start + 1..]);
                if is_real_value(raw, false) {
                    return true;
                }
            }
            b'`' => {
                let raw = extract_unquoted(&line[v_start + 1..]);
                if is_real_value(raw, false) {
                    return true;
                }
            }
            _ => {
                let raw = extract_unquoted(&line[v_start..]);
                if is_real_value(raw, false) {
                    return true;
                }
            }
        }
    }
    false
}

#[derive(Clone, Copy)]
enum SecretKeyKind {
    PasswordOrSecret,
    KeyOrToken,
}

/// Klassifiziert einen extrahierten Schlüsselnamen nach expliziter Ausschluss- und Suffix-Allowlist.
fn classify_secret_key(raw: &str) -> Option<SecretKeyKind> {
    if raw.len() > 96 {
        return None;
    }
    // Normalisieren auf ASCII-Kleinbuchstaben mit `-` -> `_` (ohne Heap-Allokation)
    let mut buf = [0u8; 96];
    for (i, &c) in raw.as_bytes().iter().enumerate() {
        buf[i] = if c == b'-' { b'_' } else { c.to_ascii_lowercase() };
    }
    let k = std::str::from_utf8(&buf[..raw.len()]).ok()?;

    // 1. Explizite Ausschlüsse harmloser Technik- und Konfigurationsnamen
    if k.contains("bypass") || k == "oldpwd" || k == "old_pwd" {
        return None;
    }
    const EXCLUDED_EXACT_OR_SUFFIX: &[&str] = &[
        "primary_key",
        "foreign_key",
        "cache_key",
        "sort_key",
        "path_key",
        "stem_key",
        "target_key",
        "public_key",
        "pub_key",
        "pubkey",
        "api_key_env",
        "token_budget",
        "token_count",
        "max_tokens",
        "min_tokens",
        "input_tokens",
        "output_tokens",
        "total_tokens",
        "prompt_tokens",
        "completion_tokens",
        "context_tokens",
        "secret_suspect",
    ];
    if EXCLUDED_EXACT_OR_SUFFIX
        .iter()
        .any(|ex| k == *ex || ends_with_segment(k, ex))
    {
        return None;
    }
    // Metadaten-Suffixe, die auf Umgebungsvariable/Pfad/Limit/Policy verweisen statt auf den Wert
    const META_SUFFIXES: &[&str] = &[
        "_env",
        "_var",
        "_file",
        "_path",
        "_dir",
        "_url",
        "_uri",
        "_endpoint",
        "_header",
        "_name",
        "_field",
        "_label",
        "_hint",
        "_prompt",
        "_count",
        "_budget",
        "_limit",
        "_len",
        "_length",
        "_size",
        "_max",
        "_min",
        "_ttl",
        "_expiry",
        "_expires",
        "_timeout",
        "_type",
        "_format",
        "_mode",
        "_policy",
        "_alg",
        "_algo",
        "_algorithm",
        "_enabled",
        "_required",
        "_optional",
        "_flag",
        "_check",
        "_verify",
        "_valid",
        "_version",
        "_prefix",
        "_suffix",
        "_pattern",
        "_regex",
        "_mask",
        "_placeholder",
        "_example",
        "_ref",
        "_source",
        "_suspect",
    ];
    if META_SUFFIXES.iter().any(|s| k.ends_with(s)) {
        return None;
    }

    // 2. Explizite Geheimnis-Allowlist (Passwort / Passphrase / Secret)
    const PASSWORD_SUFFIXES: &[&str] = &[
        "password",
        "passwort",
        "passwd",
        "pwd",
        "db_pass",
        "smtp_pass",
        "passphrase",
        "client_secret",
    ];
    if PASSWORD_SUFFIXES
        .iter()
        .any(|s| k == *s || ends_with_segment(k, s))
    {
        return Some(SecretKeyKind::PasswordOrSecret);
    }
    // `*_secret*` (Segment `secret`, `secret<Ziffern>` oder `secretkey`, z. B. `secret_key`,
    // `jwt_secret`, `aws_secret_access_key`, `app_secret_v2`, ohne `secretary`)
    if has_secret_segment(k) {
        return Some(SecretKeyKind::PasswordOrSecret);
    }

    // 3. Explizite zusammengesetzte Schlüssel-/Token-Allowlist
    const KEY_TOKEN_SUFFIXES: &[&str] = &[
        "api_key",
        "apikey",
        "access_key",
        "private_key",
        "signing_key",
        "auth_key",
        "token",
    ];
    if KEY_TOKEN_SUFFIXES
        .iter()
        .any(|s| k == *s || ends_with_segment(k, s))
    {
        return Some(SecretKeyKind::KeyOrToken);
    }

    None
}

fn has_secret_segment(k: &str) -> bool {
    k.split('_').any(|seg| {
        seg == "secret"
            || seg == "secretkey"
            || (seg.starts_with("secret")
                && seg.len() > 6
                && seg.as_bytes()[6..].iter().all(u8::is_ascii_digit))
    })
}

fn ends_with_segment(k: &str, suffix: &str) -> bool {
    k.len() > suffix.len()
        && k.ends_with(suffix)
        && k.as_bytes()[k.len() - suffix.len() - 1] == b'_'
}

fn extract_quoted(s: &str, quote: char) -> Option<&str> {
    let mut chars = s.char_indices().peekable();
    while let Some((idx, ch)) = chars.next() {
        if ch == '\\'
            && let Some(&(_, next)) = chars.peek()
            && (next == quote || next == '\\')
        {
            let _ = chars.next();
            continue;
        }
        if ch == quote {
            return Some(&s[..idx]);
        }
    }
    None
}

fn extract_unquoted(s: &str) -> &str {
    let end = s
        .char_indices()
        .find(|&(_, c)| {
            c.is_whitespace() || matches!(c, '"' | '\'' | '`' | ',' | ';' | ')' | ']' | '}')
        })
        .map_or(s.len(), |(i, _)| i);
    &s[..end]
}

/// Erkennt harmlose Kebab-Case-Identifier wie `my-service-key`, `my-service-v2`, `auth-token-2026`.
fn is_kebab_identifier(v: &str) -> bool {
    if !v.contains('-') || v.starts_with('-') || v.ends_with('-') || v.contains("--") {
        return false;
    }
    if !v
        .bytes()
        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-')
    {
        return false;
    }
    let mut has_alpha_seg = false;
    for seg in v.split('-') {
        if seg.is_empty() {
            return false;
        }
        if seg.bytes().all(|c| c.is_ascii_lowercase()) {
            if seg.len() >= 2 {
                has_alpha_seg = true;
            }
            continue;
        }
        let is_short_num = seg.len() <= 4 && seg.bytes().all(|c| c.is_ascii_digit());
        let is_version = seg.starts_with('v')
            && (2..=4).contains(&seg.len())
            && seg.as_bytes()[1..].iter().all(u8::is_ascii_digit);
        if !is_short_num && !is_version {
            return false;
        }
    }
    has_alpha_seg
}

/// Erkennt Umgebungsvariablen-Namen wie `OPENAI_API_KEY`, `MY_SECRET_V2`, `DB_PASS_1`.
fn is_env_var_name(v: &str) -> bool {
    if !v.contains('_') || v.starts_with('_') || v.ends_with('_') {
        return false;
    }
    if !v
        .bytes()
        .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == b'_')
    {
        return false;
    }
    let mut has_alpha_seg = false;
    for seg in v.split('_') {
        if seg.is_empty() {
            return false;
        }
        if seg.bytes().all(|c| c.is_ascii_uppercase()) {
            if seg.len() >= 2 {
                has_alpha_seg = true;
            }
            continue;
        }
        let is_short_num = seg.len() <= 4 && seg.bytes().all(|c| c.is_ascii_digit());
        let is_version = seg.starts_with('V')
            && (2..=4).contains(&seg.len())
            && seg.as_bytes()[1..].iter().all(u8::is_ascii_digit);
        if !is_short_num && !is_version {
            return false;
        }
    }
    has_alpha_seg
}

/// Erkennt harmlose versionierte `snake_case_v2`-Identifier.
fn is_versioned_snake_identifier(v: &str) -> bool {
    if !v.contains('_') || v.starts_with('_') || v.ends_with('_') {
        return false;
    }
    if !v
        .bytes()
        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'_')
    {
        return false;
    }
    let mut has_alpha_seg = false;
    for seg in v.split('_') {
        if seg.is_empty() {
            return false;
        }
        if seg.bytes().all(|c| c.is_ascii_lowercase()) {
            if seg.len() >= 2 {
                has_alpha_seg = true;
            }
            continue;
        }
        let is_version = seg.starts_with('v')
            && (2..=4).contains(&seg.len())
            && seg.as_bytes()[1..].iter().all(u8::is_ascii_digit);
        if !is_version {
            return false;
        }
    }
    has_alpha_seg
}

fn is_file_path(v: &str) -> bool {
    let b = v.as_bytes();
    if b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && matches!(b[2], b'\\' | b'/') {
        return true;
    }
    if v.starts_with("./") || v.starts_with("../") || v.starts_with("~/") {
        return true;
    }
    v.starts_with('/') && v[1..].contains('/')
}

fn looks_like_code_expr(v: &str) -> bool {
    if v.starts_with(['&', '*'])
        || v.contains('(')
        || v.contains('[')
        || v.contains("::")
        || v.contains("->")
        || v.contains("=>")
    {
        return true;
    }
    let l = v.to_ascii_lowercase();
    l.starts_with("process.env.")
        || l.starts_with("os.env")
        || l.starts_with("os.get")
        || l.starts_with("self.")
        || l.starts_with("this.")
        || l.starts_with("config.")
        || l.starts_with("settings.")
}

/// Ein einzelner Wert, der wie ein echtes Geheimnis aussieht: mindestens 8 Zeichen, kein
/// Platzhalter, keine Umgebungsvariable, kein Pfad, kein Kebab-Identifier, und Ziffern oder
/// echte Sonderzeichen neben Buchstaben.
fn is_real_value(v: &str, quoted: bool) -> bool {
    if v.chars().count() < 8 {
        return false;
    }
    if !quoted && looks_like_code_expr(v) {
        return false;
    }
    if is_file_path(v)
        || is_kebab_identifier(v)
        || is_env_var_name(v)
        || is_versioned_snake_identifier(v)
    {
        return false;
    }
    let l = v.to_ascii_lowercase();
    let placeholder = v.starts_with(['<', '$', '%', '{', '['])
        || v.contains("***")
        || v.contains('…')
        || v.contains("...")
        || v.contains("://")
        || l.starts_with("env:")
        || l.starts_with("http")
        || l.starts_with("test_")
        || l.starts_with("test-")
        || l.contains("_test")
        || l.contains("-test")
        || l.contains("example")
        || l.contains("beispiel")
        || l.contains("placeholder")
        || l.contains("changeme")
        || l.contains("your")
        || l.contains("dein")
        || l.contains("dummy")
        || l.contains("fake")
        || l.contains("sample")
        || l.contains("redact")
        || l.contains("xxxx")
        || matches!(
            l.as_str(),
            "required" | "optional" | "none" | "null" | "true" | "false" | "undefined" | "default"
        );
    if placeholder {
        return false;
    }
    let letters = v.chars().any(char::is_alphabetic);
    let other = v.chars().any(|c| {
        c.is_ascii_digit()
            || (c.is_ascii_punctuation() && c != '.' && c != '-' && c != '_')
    });
    letters && other
}

/// Prüft zitierte Mehrwort-Passphrasen (z. B. `"correct horse battery staple"`,
/// `"Winter Sonne Kaffee 2026!"`) ohne Fehlalarme bei alltäglicher Prosa oder UI-Meldungen.
fn is_quoted_passphrase(inner: &str) -> bool {
    let trimmed = inner.trim();
    if trimmed.len() != inner.len() || trimmed.contains('\t') {
        return false;
    }
    if trimmed.starts_with(['<', '$', '%', '{', '['])
        || trimmed.contains("***")
        || trimmed.contains("...")
        || trimmed.contains('…')
        || trimmed.contains("://")
    {
        return false;
    }
    let l = trimmed.to_ascii_lowercase();
    if l.contains("xxxx")
        || l.starts_with("env:")
        || l.contains("placeholder")
        || l.contains("changeme")
        || l.contains("example")
        || l.contains("beispiel")
    {
        return false;
    }

    let words: Vec<&str> = trimmed.split_whitespace().collect();
    if words.len() < 2 || words.len() > 8 {
        return false;
    }
    // Normale Sätze enden mit `.` oder `?`; Passphrasen nicht (Ausrufezeichen `!` ist üblich).
    if trimmed.ends_with('.') || trimmed.ends_with('?') {
        return false;
    }

    let has_digit_or_strong_sym = trimmed.chars().any(|c| {
        c.is_ascii_digit()
            || matches!(
                c,
                '!' | '@' | '#' | '$' | '%' | '^' | '&' | '*' | '+' | '=' | '~'
            )
    });

    // Meta-/UI-/Doku-Schlüsselwörter schließen Prosa-Meldungen und Platzhalter sofort aus.
    const PROSE_META_WORDS: &[&str] = &[
        // Englisch
        "password",
        "passwort",
        "passwd",
        "secret",
        "token",
        "apikey",
        "credential",
        "credentials",
        "placeholder",
        "example",
        "sample",
        "dummy",
        "changeme",
        "replace",
        "enter",
        "insert",
        "input",
        "specify",
        "provide",
        "required",
        "optional",
        "invalid",
        "incorrect",
        "expired",
        "missing",
        "empty",
        "default",
        "unknown",
        "error",
        "failed",
        "unauthorized",
        "forbidden",
        "keychain",
        "1password",
        "bitwarden",
        "keepass",
        "vault",
        "env",
        "environment",
        "variable",
        "config",
        "configured",
        "stored",
        "saved",
        "managed",
        "generated",
        "automatically",
        "characters",
        "chars",
        "length",
        "minimum",
        "maximum",
        "username",
        "email",
        "login",
        "account",
        "admin",
        "copy",
        "paste",
        "reset",
        "forgot",
        "confirm",
        "verify",
        "documentation",
        "docs",
        "wiki",
        "see",
        "ask",
        "contact",
        "commit",
        "leave",
        "keep",
        "current",
        "production",
        "staging",
        "development",
        "localhost",
        "value",
        "test",
        "foo",
        "bar",
        "baz",
        "qux",
        "quux",
        "lorem",
        "ipsum",
        "todo",
        "tbd",
        "fixme",
        // Deutsch
        "beispiel",
        "platzhalter",
        "eingeben",
        "eintragen",
        "angeben",
        "ersetzen",
        "erforderlich",
        "pflichtfeld",
        "ungueltig",
        "ungültig",
        "falsch",
        "abgelaufen",
        "fehlt",
        "leer",
        "standard",
        "fehler",
        "umgebung",
        "umgebungsvariable",
        "gespeichert",
        "erzeugt",
        "automatisch",
        "zeichen",
        "mindestens",
        "laenge",
        "länge",
        "benutzername",
        "anmeldung",
        "kopieren",
        "zuruecksetzen",
        "zurücksetzen",
        "bestaetigen",
        "bestätigen",
        "siehe",
        "bitte",
        "hier",
        "eintrag",
        "doku",
        "dokumentation",
        "gesetzt",
        "geladen",
        "lesen",
        "nutzen",
        "verwenden",
        "waehlen",
        "wählen",
    ];
    const STOP_WORDS: &[&str] = &[
        // Englisch
        "a", "an", "the", "and", "or", "for", "with", "from", "that", "this", "these", "those",
        "is", "are", "was", "were", "be", "been", "being", "have", "has", "had", "do", "does",
        "did", "will", "would", "could", "should", "must", "can", "may", "not", "cannot", "your",
        "our", "their", "his", "her", "its", "you", "they", "them", "to", "of", "in", "on", "at",
        "by", "as", "if", "it", "my", "we", "no", "into", "onto", "over", "under", "after",
        "before", "during", "about", "without", "within", "between", "through", "only", "also",
        "then", "than", "when", "where", "which", "while", "here", "there", "please", "use",
        "using", "used", "need", "needs", "make", "set", "get", "check", "allow", "allows",
        // Deutsch
        "der", "die", "das", "den", "dem", "des", "ein", "eine", "einer", "eines", "einem",
        "einen", "und", "oder", "aber", "nicht", "kein", "keine", "keinen", "mit", "von", "vom",
        "aus", "bei", "beim", "fuer", "für", "ueber", "über", "unter", "nach", "vor", "zum",
        "zur", "ist", "sind", "war", "waren", "wird", "werden", "wurde", "wurden", "hat", "haben",
        "hatte", "kann", "koennen", "können", "muss", "muessen", "müssen", "soll", "sollte",
        "darf", "dein", "deine", "deinen", "ihr", "ihre", "unsere", "dort", "nur", "noch",
        "schon", "dann", "wenn", "weil", "dass", "sowie", "sein", "seine", "im", "am", "zu",
        "ob", "es", "er", "du", "ja", "da",
    ];

    let mut stop_count = 0usize;
    let mut norm_words: Vec<String> = Vec::with_capacity(words.len());
    for w in &words {
        let clean = w
            .trim_matches(|c: char| matches!(c, ',' | '.' | ':' | ';' | '?' | '!' | '(' | ')'))
            .to_lowercase();
        if clean.is_empty() {
            continue;
        }
        if PROSE_META_WORDS.contains(&clean.as_str()) {
            return false;
        }
        if STOP_WORDS.contains(&clean.as_str()) {
            stop_count += 1;
        }
        norm_words.push(clean);
    }

    let char_len = trimmed.chars().count();
    let has_letters = trimmed.chars().any(char::is_alphabetic);
    if !has_letters {
        return false;
    }

    if has_digit_or_strong_sym {
        // Komplexe Mehrwort-Passphrase mit Ziffer oder Sonderzeichen (ab 2 Wörtern, >= 12 Zeichen)
        char_len >= 12 && stop_count < 2
    } else {
        // Reine Diceware-/Wort-Passphrase: 3..=8 verschiedene Wörter, >= 16 Zeichen, keine Stoppwörter
        if norm_words.len() < 3 || char_len < 16 || stop_count > 0 {
            return false;
        }
        if norm_words.iter().any(|w| w.chars().count() < 3) {
            return false;
        }
        let mut uniq = norm_words.clone();
        uniq.sort();
        uniq.dedup();
        uniq.len() >= 3
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk(prefix: &str, body: &str) -> String {
        format!("{prefix}{body}")
    }

    #[test]
    fn finds_classes_without_values() {
        let t = [
            "harmlos",
            "-----BEGIN OPENSSH PRIVATE KEY-----",
            &mk("key = sk-ant-api03-", "a1B2c3D4e5F6g7H8i9J0k1L2"),
            &mk("export GH=ghp_", "a1B2c3D4e5F6g7H8i9J0k1L2m3N4o5P6q7R8"),
            &mk("AKIA", "ABCD1234EFGH5678"),
            &format!(
                "Bearer {}.{}.{}",
                "eyJhbGciOiJIUzI1NiJ9", "eyJzdWIiOiIxMjM0NTY3ODkwIn0", "abcdefghijkl0123"
            ),
            "password: Hunter2!xyz",
            "PASSWORT=geheim123",
        ]
        .join("\n");
        let got = scan(&t);
        let classes: Vec<_> = got.iter().map(|(l, c)| format!("{l}:{c}")).collect();
        assert_eq!(
            classes,
            [
                "2:private-key",
                "3:api-key",
                "4:api-key",
                "5:api-key",
                "6:jwt",
                "7:password-assign",
                "8:password-assign",
            ]
        );
        // Vertrag §13.9: scan liefert ausschließlich (Zeile, bekannte Klasse)
        for (_, cls) in &got {
            assert!(CLASSES.contains(cls), "unbekannte Klasse: {cls}");
        }
    }

    #[test]
    fn ignores_common_noise() {
        for l in [
            "SHA-256 3f786850e387550fdab836ed7e6dc881de23001b3f786850e387550fdab836ed",
            "Commit 853780a7c1e5d2b0f9a8c7e6d5b4a3f2e1d0c9b8",
            "kontakt@example.org",
            "password: <dein Passwort>",
            "token = $GITHUB_TOKEN",
            "api_key: env:OPENAI_API_KEY",
            "Das Token muss gesetzt sein: ja",
            "password: required",
            "tokenizer: unicode61",
            "if token == expected",
            "AKIAKOLLEKTIVE GROSSBUCHSTABEN",
            "sk-learn ist eine Bibliothek",
            "secret: ***",
        ] {
            assert_eq!(classify_line(l), None, "{l}");
        }
    }

    #[test]
    fn detects_all_modern_api_prefixes_and_private_keys() {
        let body24 = "a1B2c3D4e5F6g7H8i9J0k1L2";
        let body36 = "a1B2c3D4e5F6g7H8i9J0k1L2m3N4o5P6q7R8";
        let body42 = "a1B2c3D4e5F6g7H8i9J0k1_L2m3N4o5P6q7R8s9T0u";
        let cases: Vec<(String, &str)> = vec![
            // PEM & Age
            ("-----BEGIN RSA PRIVATE KEY-----".into(), "private-key"),
            ("-----BEGIN EC PRIVATE KEY-----".into(), "private-key"),
            ("-----BEGIN PRIVATE KEY-----".into(), "private-key"),
            ("-----BEGIN ENCRYPTED PRIVATE KEY-----".into(), "private-key"),
            ("-----BEGIN PGP PRIVATE KEY BLOCK-----".into(), "private-key"),
            (
                mk(
                    "AGE-SECRET-KEY-1",
                    "QPZRY9X8GF2TVDW0S3JN54KHCE6MUA7LQPZRY9X8GF2TVDW0S3JN54KHCE",
                ),
                "private-key",
            ),
            // OpenAI (inkl. Legacy `sk-`)
            (mk("sk-proj-", body24), "api-key"),
            (mk("sk-svcacct-", body24), "api-key"),
            (mk("sk-admin-", body24), "api-key"),
            (mk("sk-live-", body24), "api-key"),
            (mk("sk-", body36), "api-key"),
            // Anthropic & OpenRouter
            (mk("sk-ant-", body24), "api-key"),
            (mk("sk-or-v1-", "9f8e7d6c5b4a3210fedcba9876543210"), "api-key"),
            // Stripe
            (mk("sk_live_", body24), "api-key"),
            (mk("rk_live_", body24), "api-key"),
            (mk("whsec_", "a1B2c3D4e5F6g7H8i9J0k1L2+/=="), "api-key"),
            // AWS
            (mk("AKIA", "ABCD1234EFGH5678"), "api-key"),
            (mk("ASIA", "1234ABCD5678EFGH"), "api-key"),
            // GitHub
            (mk("ghp_", body36), "api-key"),
            (mk("gho_", body36), "api-key"),
            (mk("ghu_", body36), "api-key"),
            (mk("ghs_", body36), "api-key"),
            (mk("ghr_", body36), "api-key"),
            (mk("github_pat_", body42), "api-key"),
            // GitLab
            (mk("glpat-", body24), "api-key"),
            (mk("glrt-", body24), "api-key"),
            (mk("glcbt-", body24), "api-key"),
            // Slack Tokens & Webhook
            (mk("xoxb-", "123456789012-123456789012-a1B2c3D4e5F6g7H8"), "api-key"),
            (mk("xoxp-", "123456789012-123456789012-a1B2c3D4e5F6g7H8"), "api-key"),
            (mk("xoxa-", "2-123456789012-a1B2c3D4e5F6g7H8i9J0"), "api-key"),
            (mk("xoxr-", "1-123456789012-a1B2c3D4e5F6g7H8i9J0"), "api-key"),
            (mk("xapp-", "1-A0123456789-1234567890123-a1b2c3d4e5f6"), "api-key"),
            (
                mk(
                    "https://hooks.slack.com/services/",
                    "T12345678/B87654321/a1B2c3D4e5F6g7H8i9J0k1L2",
                ),
                "webhook",
            ),
            // Discord Webhooks
            (
                mk(
                    "https://discord.com/api/webhooks/",
                    "123456789012345678/AbCdEf123456_GhIjKl789012-MnOpQr",
                ),
                "webhook",
            ),
            (
                mk(
                    "https://discordapp.com/api/webhooks/",
                    "987654321098765432/AbCdEf123456_GhIjKl789012-MnOpQr",
                ),
                "webhook",
            ),
            // Google
            (mk("AIza", "SyA1b2C3d4E5f6G7h8I9j0K1l2M3n4O5p6Q"), "api-key"),
            (mk("ya29.", "a0AfH6SMBx9K2pL4mN7qR8tV1wX3yZ5aB6cD"), "api-key"),
            // HuggingFace (mit Ziffern UND rein alphabetisch gemischt-case)
            (mk("hf_", "a1B2c3D4e5F6g7H8i9J0k1L2m3N4o5P6q7"), "api-key"),
            (mk("hf_", "AbCdEfGhIjKlMnOpQrStUvWxYzAbCdEfGh"), "api-key"),
            // npm & PyPI
            (mk("npm_", body36), "api-key"),
            (mk("pypi-", "AgEIcHlwaS5vcmc1234567890AbCdEfGhIjKl"), "api-key"),
            // SendGrid
            (mk("SG.", "a1B2c3D4e5F6g7H8i9J0k1.L2m3N4o5P6q7R8s9T0u1V2w3X4y5Z6"), "api-key"),
            // Resend
            (mk("re_", "12345678_9aBcDeFgHiJkLmNoPqRsTuVw"), "api-key"),
            (mk("re_", body24), "api-key"),
            // Supabase
            (mk("sbp_", "0123456789abcdef0123456789abcdef01234567"), "api-key"),
            (mk("sb_secret_", body24), "api-key"),
            // Groq, xAI, Perplexity, Replicate
            (mk("gsk_", body24), "api-key"),
            (mk("xai-", body24), "api-key"),
            (mk("pplx-", body24), "api-key"),
            (mk("r8_", body24), "api-key"),
            // Telegram Bot Token (standalone & in API-URL mit `/bot`)
            (mk("1234567890:AA", "HdqTcvCH1vGWJxfSeofSAs0K5PALDsaw1"), "api-key"),
            (
                mk(
                    "https://api.telegram.org/bot123456789:AA",
                    "HdqTcvCH1vGWJxfSeofSAs0K5PALDsaw1/getMe",
                ),
                "api-key",
            ),
        ];
        assert!(
            PREFIX_RULES.len() >= 35,
            "erwartet mindestens 35 Präfixregeln, gefunden: {}",
            PREFIX_RULES.len()
        );
        for (line, expected) in cases {
            assert_eq!(classify_line(&line), Some(expected), "failed on: {line}");
        }
    }

    #[test]
    fn detects_db_and_basic_auth_urls_and_ignores_placeholders() {
        for real in [
            "postgres://app_prod:Str0ngDbP@ss99@db.prod.internal:5432/billing",
            "postgresql://svc:K9x!pQ2mL7@10.0.1.5:5432/app",
            "mysql://root:Pr0dMysql99!@db.company.net:3306/shop",
            "mongodb://writer:M0ngoSec!88@mongo1.internal:27017/logs",
            "mongodb+srv://writer:M0ngoSec!88@cluster0.xyz.mongodb.net/app",
            "redis://:rEd1sAuthK3y99@cache.prod.internal:6379/0",
            "rediss://default:rEd1sAuthK3y99@upstash-prod.upstash.io:6379",
            "amqp://worker:Rab9Bit!Pass22@mq.internal:5672/prod",
            "https://deploy_bot:H7tP!Basic99@artifacts.company.internal/pkg",
            "[link](postgres://app:Str0ngDb99@db.internal:5432/app)",
        ] {
            assert_eq!(classify_line(real), Some("auth-url"), "should detect: {real}");
        }

        for benign in [
            "postgres://user:pass@localhost/db",
            "postgres://user:pass@localhost:5432/mydb",
            "postgres://postgres:postgres@localhost:5432/dev",
            "postgres://dev:devpass123@localhost:5432/app",
            "postgres://<user>:<pass>@db.internal:5432/app",
            "postgresql://${DB_USER}:${DB_PASS}@db.prod.internal/app",
            "mysql://root:changeme@db.internal:3306/shop",
            "mysql://app:example123@db.internal:3306/shop",
            "mongodb://app:xxxxxxxx@mongo.internal:27017/app",
            "redis://:xxx@redis.internal:6379",
            "https://user:pass@example.com/api",
            "https://alice:S3cret!99@example.com/api",
            "https://git@github.com/org/repo.git",
            "https://github.com/org/repo/blob/main/user@domain.txt",
        ] {
            assert_eq!(classify_line(benign), None, "should ignore: {benign}");
        }
    }

    #[test]
    fn detects_bearer_headers_and_ignores_placeholders() {
        for real in [
            "Authorization: Bearer a1B2c3D4e5F6g7H8i9J0",
            "authorization: bearer 9f8e7d6c5b4a3210fedcba987654",
            r#"curl -H "Authorization: Bearer k9X2mP4qL7vR8nW3zB5t" https://api.internal"#,
            r#"{"Authorization": "Bearer v1.aBcDeFgHiJkLmNoP1234567890"}"#,
            r#"headers["Authorization"] = "Bearer k9X2mP4qL7vR8nW3zB5t""#,
            "Proxy-Authorization: Bearer k9X2mP4qL7vR8nW3zB5t",
        ] {
            assert_eq!(classify_line(real), Some("bearer-token"), "should detect: {real}");
        }

        // JWT und API-Key haben Vorrang vor bearer-token
        let jwt_hdr = format!(
            "Authorization: Bearer {}.{}.{}",
            "eyJhbGciOiJIUzI1NiJ9", "eyJzdWIiOiIxMjM0NTY3ODkwIn0", "abcdefghijkl0123"
        );
        assert_eq!(classify_line(&jwt_hdr), Some("jwt"));
        let sk_hdr = mk("Authorization: Bearer sk-proj-", "a1B2c3D4e5F6g7H8i9J0k1L2");
        assert_eq!(classify_line(&sk_hdr), Some("api-key"));

        for benign in [
            "Authorization: Bearer <TOKEN>",
            "Authorization: Bearer ...",
            "Authorization: Bearer YOUR_TOKEN",
            "Authorization: Bearer YOUR_TOKEN_12345678",
            "Authorization: Bearer example_bearer_123456",
            "Authorization: Bearer test-token-123456789",
            "Authorization: Bearer my_test_val_12345678",
            "Authorization: Bearer $API_TOKEN",
            "Authorization: Bearer ${ACCESS_TOKEN}",
            "Authorization: Bearer {{token}}",
            "Authorization: Bearer aaaaaaaaaaaaaaaa1111",
            "Der Header Authorization: Bearer authentifiziert Anfragen",
        ] {
            assert_eq!(classify_line(benign), None, "should ignore: {benign}");
        }
    }

    #[test]
    fn jwt_accepts_8_char_segments_and_rejects_short_or_placeholder() {
        assert_eq!(classify_line("eyJhbGci.eyJzdWIi.AbCdEf12"), Some("jwt"));
        assert_eq!(classify_line("token=eyJ12345.eyJ67890.sig_1234"), Some("jwt"));
        // 7-Zeichen-Segment ist zu kurz
        assert_eq!(classify_line("eyJhbGc.eyJzdWIi.AbCdEf12"), None);
        assert_eq!(classify_line("eyJhbGci.eyJzdWI.AbCdEf12"), None);
        assert_eq!(classify_line("eyJhbGci.eyJzdWIi.AbCdEf1"), None);
        // Platzhalter-Signatur
        assert_eq!(
            classify_line("eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.signature"),
            None
        );
        assert_eq!(
            classify_line("eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.xxxxxxxx"),
            None
        );
    }

    #[test]
    fn detects_compound_secret_assignments_and_quoted_passphrases() {
        for real in [
            "APP_SECRET_VAL=sv9a8b7c6d5e",
            "AWS_SECRET_ACCESS_KEY=wJalrXUtnFEMI/K7MDENG/bPxRfiCY9999KEY",
            "STRIPE_SECRET_KEY=st9a8b7c6d5e4f",
            "DB_PASS=Pg5ql!Pass9",
            "JWT_SECRET_KEY=k9X2mP4qL7vR",
            "OPENAI_API_KEY=custom9a8b7c6d",
            "AWS_ACCESS_KEY=custom9a8b7c6d",
            "APP_PRIVATE_KEY=pk9a8b7c6d5e4f",
            "JWT_SIGNING_KEY=sk9a8b7c6d5e4f",
            "SERVICE_AUTH_KEY=ak9a8b7c6d5e4f",
            "OAUTH_CLIENT_SECRET=cs9a8b7c6d5e4f",
            "GITHUB_TOKEN=tok9a8b7c6d5e4f",
            "PG_PASSWORD=Str0ngPg!23",
            "ADMIN_PASSWORT=Geh3im!2026",
            "MYSQL_PASSWD=My5ql!Pass9",
            "PROD_DB_PASS=Pg5ql!Pass9",
            "MAIL_SMTP_PASS=Sm7p!Pass99",
            r#"password = "correct horse battery staple""#,
            "passphrase: 'crimson falcon midnight harbor'",
            r#"DB_PASS="Winter Sonne Kaffee 2026!""#,
            r#"SMTP_PASS="my blue dragon 42""#,
            r#"{"password": "Hunter2!xyz", "user": "admin"}"#,
            r#"password = "My\"S3cret!99""#,
        ] {
            assert_eq!(
                classify_line(real),
                Some("password-assign"),
                "should detect: {real}"
            );
        }
    }

    #[test]
    fn ignores_benign_engineering_keys_kebab_prose_and_code() {
        for benign in [
            // Explizit ausgeschlossene Technik-Schlüssel
            "primary_key = id_12345",
            "foreign_key = fk_user_12345",
            "cache_key: v2_alpha",
            "sort_key = ts_2026_01",
            "path_key = proj_12345",
            "stem_key = note_001",
            "target_key = a/b-c",
            "public_key = abc123def",
            "user_public_key = ssh_ed25519_abc123",
            "bypass_sandbox = true",
            "bypass_token = AbCd1234EfGh",
            "api_key_env = OPENAI_API_KEY_2",
            "token_budget = 16000",
            "token_count = 4096",
            "max_tokens = 8192",
            // Kebab-Case & Env-Identifier
            r#"api_key = "my-kebab-case-id""#,
            r#"api_key = "my-service-v2""#,
            r#"secret = "oauth-client-2026""#,
            "token = auth_token_v2",
            "api_key = OPENAI_API_KEY",
            "secret = my_client_secret",
            // Alltagsprosa & UI-Meldungen in Anführungszeichen
            r#"password = "enter your password here""#,
            r#"password = "Passwort muss mindestens 8 Zeichen haben""#,
            r#"password = "bitte hier eintragen""#,
            r#"password = "stored in 1Password vault""#,
            r#"password = "Invalid username or password""#,
            r#"password = "the quick brown fox""#,
            r#"password = "der schnelle braune fuchs""#,
            r#"password = "not set""#,
            r#"password = "foo bar baz quux""#,
            r#"api_key = "alpha bravo charlie delta""#,
            "my_secretary = abc123def456",
            // Code-Ausdrücke, Pfade, ARNs, kurze Präfix-Fehlalarme
            r#"let api_key = std::env::var("OPENAI_API_KEY")?;"#,
            r#"api_key = os.getenv("OPENAI_API_KEY")"#,
            r#"secret = config.get("secret")"#,
            "PWD=/home/alice/proj_v2",
            r"password = C:\Users\alice\pass_1.txt",
            "arn:aws:secretsmanager:eu-central-1:123456789012:secret:my-app-Ab12Cd",
            "re_match_pattern_2026_v1 = true",
            "ASIA_PACIFIC_2026_01",
            concat!("ASIA", "1234567890ABCDEFG"),
            concat!("https://hooks.slack.com/services/", "T00000000/", "B00000000/", "XXXXXXXXXXXXXXXXXXXXXXXX"),
            concat!("https://discord.com/api/webhooks/", "<id>/<token>"),
            concat!("https://discord.com/api/webhooks/", "123456789012345678/", "YOUR_WEBHOOK_TOKEN"),
            concat!("sk-proj-", "00000000000000000000a"),
        ] {
            assert_eq!(classify_line(benign), None, "false positive on: {benign}");
        }
    }

    #[test]
    fn handles_crlf_and_unicode_boundaries_safely() {
        let text = format!(
            "Überschrift mit Umlauten äöüß — Test\r\npasswort: \"Öl Brücke Hafen 2026!\"\r\n{}\r\nEnde „…“\r\n",
            mk("Hinweis: AKIA", "ABCD1234EFGH5678")
        );
        let got = scan(&text);
        assert_eq!(got, vec![(2, "password-assign"), (3, "api-key")]);
        // Escaped non-ASCII nach Backslash in Anführungszeichen darf nicht panicken
        assert_eq!(classify_line("password = \"\\äöüß\""), None);
    }
}
