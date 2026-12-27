//! Deterministic zero-crate secret and credential scanner.
//!
//! Pure byte/ASCII scanning with no regex engine and no panics on arbitrary binary input.

/// Scan raw bytes for private keys, cloud/GitHub/Slack/npm/GitLab/JWT tokens,
/// HTTP Authorization credentials, and inline credential assignments.
///
/// Cleanly skips genuine binary payloads (containing NUL bytes and invalid UTF-8
/// in the initial 8 KiB) while still scanning valid UTF-8 text (even with embedded NUL).
///
/// Returns `Ok(())` if no secret pattern is detected, or `Err(reason)` describing the
/// first matched secret category (never echoing the secret value itself).
pub fn scan_for_secrets(content: &[u8]) -> Result<(), String> {
    if content.is_empty() || is_binary_payload(content) {
        return Ok(());
    }

    if let Some(kind) = detect_pem_private_key(content) {
        return Err(format!("potential secret detected: {kind}"));
    }
    if let Some(prefix) = detect_aws_access_key(content) {
        return Err(format!("potential secret detected: AWS access key ID ({prefix}...)"));
    }
    if let Some(prefix) = detect_github_token(content) {
        return Err(format!("potential secret detected: GitHub token ({prefix}...)"));
    }
    if let Some(prefix) = detect_provider_api_key(content) {
        return Err(format!("potential secret detected: API key ({prefix}...)"));
    }
    if detect_jwt_token(content) {
        return Err("potential secret detected: JWT bearer token (eyJ...)".to_string());
    }
    if let Some(scheme) = detect_authorization_header(content) {
        return Err(format!(
            "potential secret detected: Authorization {scheme} credential"
        ));
    }
    if let Some(scheme) = detect_url_credentials(content) {
        return Err(format!(
            "potential secret detected: embedded URL credential ({scheme}://...)"
        ));
    }
    if let Some(key_name) = detect_inline_credential(content) {
        return Err(format!(
            "potential secret detected: inline credential assignment ({key_name})"
        ));
    }

    Ok(())
}

/// Detect genuine binary payloads (PNG, ELF, gzip, etc.): contains a NUL byte AND a real
/// invalid UTF-8 byte sequence within the first 8 KiB. A UTF-8 text file with a NUL byte
/// prepended is valid UTF-8 and is NOT skipped, preventing trivial secret-scanner bypasses.
fn is_binary_payload(content: &[u8]) -> bool {
    let sample = &content[..content.len().min(8192)];
    if !sample.contains(&0) {
        return false;
    }
    match std::str::from_utf8(sample) {
        Ok(_) => false,
        Err(err) => err.error_len().is_some(),
    }
}

/// Detect `-----BEGIN ... PRIVATE KEY-----` (or `PRIVATE KEY BLOCK-----`) on a single line.
fn detect_pem_private_key(content: &[u8]) -> Option<&'static str> {
    const BEGIN_MARKER: &[u8] = b"-----BEGIN ";
    const END_MARKER: &[u8] = b"-----";
    const PRIVATE_KEY: &[u8] = b"PRIVATE KEY";

    let mut pos = 0usize;
    while pos + BEGIN_MARKER.len() <= content.len() {
        if let Some(rel) = find_subslice(&content[pos..], BEGIN_MARKER) {
            let start = pos + rel;
            let after_begin = start + BEGIN_MARKER.len();
            let line_end = find_line_end(content, after_begin);
            // Bound header scan to 96 bytes on the same line to avoid quadratic scanning.
            let scan_end = line_end.min(after_begin + 96);
            let header_tail = &content[after_begin..scan_end];
            if let Some(pk_pos) = find_subslice(header_tail, PRIVATE_KEY) {
                let after_pk = &header_tail[pk_pos + PRIVATE_KEY.len()..];
                if find_subslice(after_pk, END_MARKER).is_some() {
                    return Some("PEM private key");
                }
            }
            pos = after_begin;
        } else {
            break;
        }
    }
    None
}

/// Detect AWS IAM (`AKIA`) or STS (`ASIA`) access key IDs: prefix followed by
/// 16 uppercase ASCII alphanumeric characters with word boundaries.
fn detect_aws_access_key(content: &[u8]) -> Option<&'static str> {
    const PREFIXES: &[(&[u8], &str)] = &[(b"AKIA", "AKIA"), (b"ASIA", "ASIA")];
    const TOTAL_LEN: usize = 20;

    if content.len() < TOTAL_LEN {
        return None;
    }

    for &(prefix, label) in PREFIXES {
        let mut pos = 0usize;
        while pos + TOTAL_LEN <= content.len() {
            if let Some(rel) = find_subslice(&content[pos..], prefix) {
                let start = pos + rel;
                if start + TOTAL_LEN > content.len() {
                    break;
                }
                let prev_ok = start == 0 || !is_ident_byte(content[start - 1]);
                let next_ok = start + TOTAL_LEN == content.len()
                    || !is_ident_byte(content[start + TOTAL_LEN]);
                if prev_ok && next_ok {
                    let tail = &content[start + prefix.len()..start + TOTAL_LEN];
                    if tail
                        .iter()
                        .all(|&b| b.is_ascii_uppercase() || b.is_ascii_digit())
                    {
                        return Some(label);
                    }
                }
                pos = start + prefix.len();
            } else {
                break;
            }
        }
    }
    None
}

/// Detect GitHub personal/OAuth/app/refresh/fine-grained tokens (`ghp_`, `gho_`, `ghu_`,
/// `ghs_`, `ghr_`, `github_pat_`) followed by at least 20 ASCII alphanumeric or underscore chars.
fn detect_github_token(content: &[u8]) -> Option<&'static str> {
    const PREFIXES: &[(&[u8], &str)] = &[
        (b"github_pat_", "github_pat_"),
        (b"ghp_", "ghp_"),
        (b"gho_", "gho_"),
        (b"ghu_", "ghu_"),
        (b"ghs_", "ghs_"),
        (b"ghr_", "ghr_"),
    ];
    const MIN_SUFFIX_LEN: usize = 20;

    for &(prefix, label) in PREFIXES {
        let mut pos = 0usize;
        while pos + prefix.len() + MIN_SUFFIX_LEN <= content.len() {
            if let Some(rel) = find_subslice(&content[pos..], prefix) {
                let start = pos + rel;
                let prev_ok = start == 0 || !is_ident_byte(content[start - 1]);
                if prev_ok {
                    let tail_start = start + prefix.len();
                    let mut end = tail_start;
                    while end < content.len() && is_ident_byte(content[end]) {
                        end += 1;
                    }
                    if end - tail_start >= MIN_SUFFIX_LEN {
                        return Some(label);
                    }
                }
                pos = start + prefix.len();
            } else {
                break;
            }
        }
    }
    None
}

/// Detect standalone provider API keys and tokens (`sk-ant-`, `sk-proj-`, `sk_live_`,
/// Slack `xox*-`, npm `npm_`, GitLab `glpat-`).
fn detect_provider_api_key(content: &[u8]) -> Option<&'static str> {
    const PREFIXES: &[(&[u8], &str, usize)] = &[
        (b"sk-ant-", "sk-ant-", 20),
        (b"sk-proj-", "sk-proj-", 20),
        (b"sk_live_", "sk_live_", 20),
        (b"xoxe.xoxp-", "xoxe.xoxp-", 12),
        (b"xoxb-", "xoxb-", 10),
        (b"xoxp-", "xoxp-", 10),
        (b"xoxa-", "xoxa-", 10),
        (b"xoxr-", "xoxr-", 10),
        (b"xoxs-", "xoxs-", 10),
        (b"npm_", "npm_", 20),
        (b"glpat-", "glpat-", 20),
    ];

    for &(prefix, label, min_suffix_len) in PREFIXES {
        let mut pos = 0usize;
        while pos + prefix.len() + min_suffix_len <= content.len() {
            if let Some(rel) = find_subslice(&content[pos..], prefix) {
                let start = pos + rel;
                let prev_ok = start == 0 || !is_ident_byte(content[start - 1]);
                if prev_ok {
                    let tail_start = start + prefix.len();
                    let mut end = tail_start;
                    while end < content.len()
                        && (is_ident_byte(content[end]) || content[end] == b'-')
                    {
                        end += 1;
                    }
                    if end - tail_start >= min_suffix_len {
                        return Some(label);
                    }
                }
                pos = start + prefix.len();
            } else {
                break;
            }
        }
    }
    None
}

fn is_base64url_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'-' || b == b'_'
}

/// Detect compact JSON Web Tokens (`eyJ<header>.eyJ<payload>.<signature>`).
fn detect_jwt_token(content: &[u8]) -> bool {
    const JWT_PREFIX: &[u8] = b"eyJ";
    let mut pos = 0usize;
    while pos + 32 <= content.len() {
        let Some(rel) = find_subslice(&content[pos..], JWT_PREFIX) else {
            break;
        };
        let start = pos + rel;
        let prev_ok = start == 0 || !is_base64url_byte(content[start - 1]);
        if prev_ok {
            let mut i = start;
            while i < content.len() && is_base64url_byte(content[i]) {
                i += 1;
            }
            let header_len = i - start;
            if header_len >= 10 && i < content.len() && content[i] == b'.' {
                let p_start = i + 1;
                if content[p_start..].starts_with(JWT_PREFIX) {
                    let mut j = p_start;
                    while j < content.len() && is_base64url_byte(content[j]) {
                        j += 1;
                    }
                    let payload_len = j - p_start;
                    if payload_len >= 10 && j < content.len() && content[j] == b'.' {
                        let s_start = j + 1;
                        let mut k = s_start;
                        while k < content.len() && is_base64url_byte(content[k]) {
                            k += 1;
                        }
                        if k - s_start >= 16 {
                            return true;
                        }
                    }
                }
            }
        }
        pos = start + JWT_PREFIX.len();
    }
    false
}

/// Detect `Authorization: Bearer <token>` or `Authorization: Basic <token>` (case-insensitive).
fn detect_authorization_header(content: &[u8]) -> Option<&'static str> {
    const AUTH: &[u8] = b"authorization";

    let mut i = 0usize;
    while i + AUTH.len() < content.len() {
        if starts_with_ascii_ci(&content[i..], AUTH) {
            let prev_ok = i == 0 || !is_ident_byte(content[i - 1]);
            if prev_ok {
                let mut j = i + AUTH.len();
                // Allow optional quotes around header name in JSON (e.g. `"Authorization": "Bearer ..."`)
                if j < content.len() && (content[j] == b'"' || content[j] == b'\'') {
                    j += 1;
                }
                j = skip_hspace(content, j);
                if j < content.len() && content[j] == b':' {
                    j += 1;
                    j = skip_hspace(content, j);
                    let quote = if j < content.len() && (content[j] == b'"' || content[j] == b'\'')
                    {
                        let q = content[j];
                        j += 1;
                        Some(q)
                    } else {
                        None
                    };
                    let scheme = if starts_with_ascii_ci(&content[j..], b"bearer") {
                        j += 6;
                        Some("Bearer")
                    } else if starts_with_ascii_ci(&content[j..], b"basic") {
                        j += 5;
                        Some("Basic")
                    } else {
                        None
                    };
                    if let Some(scheme_name) = scheme {
                        let space_start = j;
                        j = skip_hspace(content, j);
                        if j > space_start && j < content.len() {
                            let val_start = j;
                            let val_end = scan_token_end(content, val_start, quote);
                            let token = &content[val_start..val_end];
                            if is_real_auth_token(token) {
                                return Some(scheme_name);
                            }
                        }
                    }
                }
            }
        }
        i += 1;
    }
    None
}

fn is_real_auth_token(token: &[u8]) -> bool {
    if token.len() < 6 {
        return false;
    }
    // Reject obvious template placeholders like `<token>`, `${TOKEN}`, `{{token}}`, `[token]`.
    if matches!(token[0], b'<' | b'$' | b'{' | b'[') {
        return false;
    }
    if token.contains(&b'<') || token.contains(&b'>') {
        return false;
    }
    // Reject masked values like `********` or `........` or `xxxxxxxx`.
    if token
        .iter()
        .all(|&b| matches!(b, b'*' | b'.' | b'x' | b'X' | b'-' | b'_'))
    {
        return false;
    }
    // Must contain at least one ASCII alphanumeric character.
    token.iter().any(|b| b.is_ascii_alphanumeric())
}

/// Detect URLs with embedded userinfo credentials such as `https://user:pass@host`,
/// `postgres://app:secret@db:5432/main`, or `redis://:secret@redis:6379`.
fn detect_url_credentials(content: &[u8]) -> Option<&'static str> {
    const SCHEMES: &[(&[u8], &str)] = &[
        (b"mongodb+srv://", "mongodb+srv"),
        (b"postgresql://", "postgresql"),
        (b"postgres://", "postgres"),
        (b"mongodb://", "mongodb"),
        (b"mariadb://", "mariadb"),
        (b"rediss://", "rediss"),
        (b"redis://", "redis"),
        (b"https://", "https"),
        (b"http://", "http"),
        (b"mysql://", "mysql"),
        (b"amqps://", "amqps"),
        (b"amqp://", "amqp"),
        (b"ldaps://", "ldaps"),
        (b"ldap://", "ldap"),
        (b"ftps://", "ftps"),
        (b"sftp://", "sftp"),
        (b"ftp://", "ftp"),
        (b"ssh://", "ssh"),
    ];

    let mut pos = 0usize;
    while pos + 8 <= content.len() {
        let Some(rel) = find_subslice(&content[pos..], b"://") else {
            break;
        };
        let sep_idx = pos + rel;
        for &(scheme_pat, label) in SCHEMES {
            let prefix_len = scheme_pat.len() - 3; // length of scheme without "://"
            if sep_idx >= prefix_len {
                let start = sep_idx - prefix_len;
                let prev_ok = start == 0
                    || !(content[start - 1].is_ascii_alphanumeric()
                        || content[start - 1] == b'+'
                        || content[start - 1] == b'-'
                        || content[start - 1] == b'.');
                if prev_ok && starts_with_ascii_ci(&content[start..], scheme_pat) {
                    let auth_start = sep_idx + 3;
                    // Scan authority section until '/', '?', '#', whitespace, quote, or bracket.
                    let mut end = auth_start;
                    let mut at_pos = None;
                    while end < content.len() {
                        let b = content[end];
                        if b == b'@' {
                            at_pos = Some(end);
                        } else if b.is_ascii_whitespace()
                            || matches!(
                                b,
                                b'/' | b'?' | b'#' | b'"' | b'\'' | b'`' | b')' | b']' | b'}' | b',' | b';'
                            )
                        {
                            break;
                        }
                        end += 1;
                    }
                    if let Some(at) = at_pos {
                        let host = &content[at + 1..end];
                        let userinfo = &content[auth_start..at];
                        if !host.is_empty() && host.iter().any(|b| b.is_ascii_alphanumeric()) {
                            if let Some(colon) = userinfo.iter().position(|&b| b == b':') {
                                let pass = &userinfo[colon + 1..];
                                if is_real_url_password(pass) {
                                    return Some(label);
                                }
                            }
                        }
                    }
                    break;
                }
            }
        }
        pos = sep_idx + 3;
    }
    None
}

fn is_real_url_password(pass: &[u8]) -> bool {
    if pass.len() < 4 {
        return false;
    }
    if matches!(pass[0], b'<' | b'$' | b'{' | b'[') {
        return false;
    }
    if pass.contains(&b'<') || pass.contains(&b'>') || pass.contains(&b'{') || pass.contains(&b'}')
    {
        return false;
    }
    if pass
        .iter()
        .all(|&b| matches!(b, b'*' | b'.' | b'x' | b'X' | b'-' | b'_'))
    {
        return false;
    }
    pass.iter().any(|b| b.is_ascii_alphanumeric())
}

/// Detect inline credential assignments such as `password=...`, `passwd=...`, `api_key=...`,
/// `api-key=...`, `secret=...`, `secret_key=...`, `access_token=...` with `=` or `:` and a
/// non-whitespace value of length >= 12.
fn detect_inline_credential(content: &[u8]) -> Option<&'static str> {
    const KEYS: &[(&[u8], &str)] = &[
        (b"secret_access_key", "secret_access_key"),
        (b"secret-access-key", "secret-access-key"),
        (b"encryption_key", "encryption_key"),
        (b"encryption-key", "encryption-key"),
        (b"access_token", "access_token"),
        (b"access-token", "access-token"),
        (b"client_secret", "client_secret"),
        (b"client-secret", "client-secret"),
        (b"private_key", "private_key"),
        (b"private-key", "private-key"),
        (b"signing_key", "signing_key"),
        (b"signing-key", "signing-key"),
        (b"secret_key", "secret_key"),
        (b"secret-key", "secret-key"),
        (b"master_key", "master_key"),
        (b"master-key", "master-key"),
        (b"auth_token", "auth_token"),
        (b"auth-token", "auth-token"),
        (b"password", "password"),
        (b"passwd", "passwd"),
        (b"api_key", "api_key"),
        (b"api-key", "api-key"),
        (b"apikey", "apikey"),
        (b"secret", "secret"),
        (b"token", "token"),
    ];
    const MIN_VALUE_LEN: usize = 12;

    let mut i = 0usize;
    while i < content.len() {
        let b = content[i];
        // Quick first-byte filter: keys only start with a, c, e, m, p, s, t (case-insensitive).
        if matches!(
            b.to_ascii_lowercase(),
            b'a' | b'c' | b'e' | b'm' | b'p' | b's' | b't'
        ) {
            // Left boundary: must not be preceded by ASCII alphanumeric (so `my_password` matches
            // while `unpassword` does not).
            let prev_ok = i == 0 || !content[i - 1].is_ascii_alphanumeric();
            if prev_ok {
                for &(key, label) in KEYS {
                    if starts_with_ascii_ci(&content[i..], key) {
                        let mut j = i + key.len();
                        // Optional closing quote on key (e.g. `"api_key": "..."`).
                        if j < content.len() && (content[j] == b'"' || content[j] == b'\'') {
                            j += 1;
                        }
                        j = skip_hspace(content, j);
                        if j >= content.len() {
                            break;
                        }
                        let sep = content[j];
                        if sep != b'=' && sep != b':' {
                            break;
                        }
                        // Skip Rust paths `::`, match arrows `=>`, and equality `==`.
                        if j + 1 < content.len() {
                            let next = content[j + 1];
                            if (sep == b':' && next == b':')
                                || (sep == b'=' && (next == b'=' || next == b'>'))
                            {
                                break;
                            }
                        }
                        j += 1;
                        j = skip_hspace(content, j);
                        if j >= content.len() || content[j] == b'\n' || content[j] == b'\r' {
                            break;
                        }

                        let (val, quoted) = extract_assignment_value(content, j);
                        if is_suspicious_credential_value(val, quoted, MIN_VALUE_LEN) {
                            return Some(label);
                        }
                        break;
                    }
                }
            }
        }
        i += 1;
    }
    None
}

fn extract_assignment_value(content: &[u8], start: usize) -> (&[u8], bool) {
    if start >= content.len() {
        return (&[], false);
    }
    let first = content[start];
    if first == b'"' || first == b'\'' {
        let q = first;
        let val_start = start + 1;
        let mut end = val_start;
        while end < content.len() && content[end] != q && content[end] != b'\n' && content[end] != b'\r'
        {
            end += 1;
        }
        (&content[val_start..end], true)
    } else {
        let mut end = start;
        while end < content.len() && !is_unquoted_value_delim(content[end]) {
            end += 1;
        }
        (&content[start..end], false)
    }
}

fn is_suspicious_credential_value(val: &[u8], _quoted: bool, min_len: usize) -> bool {
    if val.len() < min_len {
        return false;
    }
    // Must be a single non-whitespace token (prevents matching English prose sentences in quotes).
    if val.iter().any(|b| b.is_ascii_whitespace()) {
        return false;
    }
    // Reject obvious templates, env vars, structured literals, paths, and URLs.
    if matches!(val[0], b'<' | b'$' | b'{' | b'[' | b'(' | b'/') {
        return false;
    }
    if val.contains(&b'<') || val.contains(&b'>') {
        return false;
    }
    if starts_with_ascii_ci(val, b"http://") || starts_with_ascii_ci(val, b"https://") {
        return false;
    }
    if starts_with_ascii_ci(val, b"env:") || starts_with_ascii_ci(val, b"file:") {
        return false;
    }
    // Reject masked placeholders like `****************` or `................`.
    if val
        .iter()
        .all(|&b| matches!(b, b'*' | b'.' | b'x' | b'X' | b'-' | b'_'))
    {
        return false;
    }
    val.iter().any(|b| b.is_ascii_alphanumeric())
}

fn scan_token_end(content: &[u8], start: usize, quote: Option<u8>) -> usize {
    let mut end = start;
    while end < content.len() {
        let b = content[end];
        if let Some(q) = quote {
            if b == q {
                break;
            }
        }
        if b.is_ascii_whitespace() || matches!(b, b'"' | b'\'' | b',' | b';' | b')' | b']' | b'}') {
            break;
        }
        end += 1;
    }
    end
}

fn is_unquoted_value_delim(b: u8) -> bool {
    b.is_ascii_whitespace() || matches!(b, b',' | b';' | b')' | b']' | b'}' | b'"' | b'\'' | b'`')
}

fn skip_hspace(content: &[u8], mut idx: usize) -> usize {
    while idx < content.len() && (content[idx] == b' ' || content[idx] == b'\t') {
        idx += 1;
    }
    idx
}

fn find_line_end(content: &[u8], start: usize) -> usize {
    let mut idx = start;
    while idx < content.len() && content[idx] != b'\n' && content[idx] != b'\r' {
        idx += 1;
    }
    idx
}

fn is_ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

fn starts_with_ascii_ci(haystack: &[u8], needle_lower: &[u8]) -> bool {
    if haystack.len() < needle_lower.len() {
        return false;
    }
    haystack[..needle_lower.len()]
        .iter()
        .zip(needle_lower.iter())
        .all(|(&h, &n)| h.to_ascii_lowercase() == n)
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() {
        return Some(0);
    }
    if needle.len() > haystack.len() {
        return None;
    }
    let first = needle[0];
    let limit = haystack.len() - needle.len();
    let mut i = 0usize;
    while i <= limit {
        if haystack[i] == first && &haystack[i..i + needle.len()] == needle {
            return Some(i);
        }
        i += 1;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::scan_for_secrets;

    #[test]
    fn detects_pem_private_keys() {
        let rsa = b"-----BEGIN RSA PRIVATE KEY-----\nMIIEpAIBAAKCAQEA...\n-----END RSA PRIVATE KEY-----\n";
        assert!(scan_for_secrets(rsa).is_err());

        let openssh = b"-----BEGIN OPENSSH PRIVATE KEY-----\nb3BlbnNzaC...\n";
        assert!(scan_for_secrets(openssh).is_err());

        let pkcs8 = b"-----BEGIN PRIVATE KEY-----\nMC4CAQAwBQY...\n";
        assert!(scan_for_secrets(pkcs8).is_err());

        // Public keys and certificates are NOT private keys.
        let cert = b"-----BEGIN CERTIFICATE-----\nMIID...\n-----END CERTIFICATE-----\n";
        assert!(scan_for_secrets(cert).is_ok());

        let pubkey = b"-----BEGIN PUBLIC KEY-----\nMFkw...\n-----END PUBLIC KEY-----\n";
        assert!(scan_for_secrets(pubkey).is_ok());
    }

    #[test]
    fn detects_aws_access_keys() {
        assert!(scan_for_secrets(b"aws_key = AKIAIOSFODNN7EXAMPLE").is_err());
        assert!(scan_for_secrets(b"\"AKIA0123456789ABCDEF\"").is_err());
        // AWS STS temporary key IDs (constructed dynamically so static secret scanners don't alert on test fixtures)
        let aws_sts = ["sts = ", "ASIA", "IOSFODNN7EXAMPLE"].concat();
        assert!(scan_for_secrets(aws_sts.as_bytes()).is_err());

        // Too short or lowercase should not match.
        assert!(scan_for_secrets(b"AKIA12345").is_ok());
        assert!(scan_for_secrets(b"ASIA12345").is_ok());
        assert!(scan_for_secrets(b"AKIAiosfodnn7example").is_ok());
        // Embedded inside a longer identifier should not match.
        assert!(scan_for_secrets(b"MYAKIAIOSFODNN7EXAMPLE").is_ok());
        assert!(scan_for_secrets(b"AKIAIOSFODNN7EXAMPLEEXTRA").is_ok());
        let embedded_sts = ["MY", "ASIA", "IOSFODNN7EXAMPLE"].concat();
        assert!(scan_for_secrets(embedded_sts.as_bytes()).is_ok());
    }

    #[test]
    fn detects_github_tokens_and_provider_api_keys() {
        for sample in [
            ["token=", "ghp_", "1234567890abcdefghij123456"].concat(),
            ["gho_", "ABCDEFGHIJ1234567890"].concat(),
            ["ghu_", "a1b2c3d4e5f6g7h8i9j0k1"].concat(),
            ["ghs_", "00001111222233334444"].concat(),
            ["ghr_", "zzzz9999yyyy8888xxxx"].concat(),
            ["github_pat_", "11ABCDEFG0123456789_xyz987654321"].concat(),
            // Standalone API keys (`sk-ant-`, `sk-proj-`, `sk_live_`).
            ["sk-ant-", "api03-1234567890abcdefghij"].concat(),
            ["\"", "sk-proj-", "1234567890abcdefghij99\""].concat(),
            ["sk_live_", "51HabcDEF1234567890xyz"].concat(),
        ] {
            assert!(scan_for_secrets(sample.as_bytes()).is_err(), "expected detection for synthetic fixture");
        }

        // Short suffixes (< 20 chars) should not trigger.
        assert!(scan_for_secrets(b"ghp_short123").is_ok());
        assert!(scan_for_secrets(b"github_pat_short123").is_ok());
        assert!(scan_for_secrets(b"sk-ant-short123").is_ok());
        assert!(scan_for_secrets(b"sk-proj-short").is_ok());
        assert!(scan_for_secrets(b"sk_live_short").is_ok());
        // Prefix embedded inside identifier should not trigger.
        let embedded_ghp = ["my", "ghp_", "1234567890abcdefghij123456"].concat();
        let embedded_sk = ["my", "sk_live_", "51HabcDEF1234567890xyz"].concat();
        assert!(scan_for_secrets(embedded_ghp.as_bytes()).is_ok());
        assert!(scan_for_secrets(embedded_sk.as_bytes()).is_ok());
    }

    #[test]
    fn detects_authorization_headers() {
        assert!(scan_for_secrets(b"Authorization: Bearer eyJhbGciOiJIUzI1NiJ9.abc").is_err());
        assert!(scan_for_secrets(b"authorization: basic dXNlcjpwYXNzMTIz").is_err());
        assert!(scan_for_secrets(b"{\"Authorization\": \"Bearer sk_live_9876543210\"}").is_err());

        // Documentation placeholders and masked tokens should pass.
        assert!(scan_for_secrets(b"Authorization: Bearer <token>").is_ok());
        assert!(scan_for_secrets(b"Authorization: Bearer ${API_TOKEN}").is_ok());
        assert!(scan_for_secrets(b"Authorization: Basic ********").is_ok());
    }

    #[test]
    fn detects_inline_credentials_and_avoids_false_positives() {
        assert!(scan_for_secrets(b"password=SuperSecretValue123").is_err());
        assert!(scan_for_secrets(b"PASSWD: 'MyProductionPass99'").is_err());
        assert!(scan_for_secrets(b"\"api_key\": \"sk_live_abcdefgh123456\"").is_err());
        assert!(scan_for_secrets(b"api-key: 998877665544332211").is_err());
        assert!(scan_for_secrets(b"secret=top_secret_token_9876").is_err());
        assert!(scan_for_secrets(b"access_token=ya29.a0AfH6SMBx987654").is_err());

        // Short placeholders, env refs, prose, and normal markdown/JSON must pass.
        assert!(scan_for_secrets(b"").is_ok());
        assert!(scan_for_secrets(b"password=short").is_ok());
        assert!(scan_for_secrets(b"api_key=${MY_API_KEY_ENV_VAR}").is_ok());
        assert!(scan_for_secrets(b"password: <enter-your-password-here>").is_ok());
        assert!(scan_for_secrets(b"secret: \"enter your secret phrase here\"").is_ok());
        assert!(scan_for_secrets(b"{\"check_secrets\": true, \"status\": \"done\"}").is_ok());
        assert!(scan_for_secrets(b"# Security\nNever commit a password or api_key to git.\n").is_ok());
        assert!(scan_for_secrets(b"if password == \"expected_test_fixture_val\" {}").is_ok());
        assert!(scan_for_secrets(b"let x = secret::compute_hash();").is_ok());
        // Arbitrary non-UTF8 binary data must not panic.
        assert!(scan_for_secrets(&[0xff, 0x00, 0xfe, 0x80, 0x01, 0x02]).is_ok());
    }

    #[test]
    fn detects_jwt_slack_npm_gitlab_generic_tokens_and_skips_binary_cleanly() {
        // JWT token (header.payload.signature)
        let jwt = b"eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.dozjgNryP4J3jVmNHl0w5N_XgL0n3I9PlFUP0THsR8U";
        assert!(scan_for_secrets(jwt).is_err(), "JWT must be detected");

        // Slack, npm, and GitLab synthetic tokens (constructed dynamically to avoid static scanner false positives)
        for sample in [
            ["xoxb", "-1234567890-abcdef123456"].concat(),
            ["xoxp", "-1234567890-abcdef123456"].concat(),
            ["xoxa", "-1234567890-abcdef123456"].concat(),
            ["xoxr", "-1234567890-abcdef123456"].concat(),
            ["xoxs", "-1234567890-abcdef123456"].concat(),
            ["npm_", "1234567890abcdefghij123456"].concat(),
            ["glpat-", "1234567890abcdefghij"].concat(),
        ] {
            assert!(scan_for_secrets(sample.as_bytes()).is_err());
        }

        // Generic *_TOKEN= and *_SECRET= inline credentials
        assert!(scan_for_secrets(b"GITHUB_TOKEN=super_secret_token_9999").is_err());
        assert!(scan_for_secrets(b"MY_APP_SECRET=another_secret_value_88").is_err());
        assert!(scan_for_secrets(b"api-token: abcdef1234567890").is_err());

        // Genuine binary blob (NUL + invalid UTF-8) is skipped cleanly without false positives.
        let mut png_like = vec![0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0xff, 0xfe];
        png_like.extend_from_slice(b"password=NotARealTextSecret12345");
        assert!(scan_for_secrets(&png_like).is_ok());

        // Security check: prepending a NUL byte to a UTF-8 PEM key MUST NOT bypass secret scanning!
        let mut nul_bypass = vec![0x00];
        nul_bypass.extend_from_slice(b"-----BEGIN RSA PRIVATE KEY-----\nMIIE...\n");
        assert!(
            scan_for_secrets(&nul_bypass).is_err(),
            "prepended NUL on UTF-8 text must not bypass secret scanner"
        );
    }

    #[test]
    fn detects_url_credentials_crlf_pem_secret_keys_and_avoids_sha256_uuid_false_positives() {
        // Embedded URL credentials across HTTP(S) and database schemes.
        assert!(scan_for_secrets(b"endpoint = https://user:pass@host.example.com/api").is_err());
        assert!(scan_for_secrets(b"postgres://app:MyProdPass123@db.internal:5432/prod").is_err());
        assert!(scan_for_secrets(b"redis://:SuperSecret99@redis.local:6379/0").is_err());
        let mongo_uri = ["mongodb+srv://", "admin", ":", "ClusterPass88", "@cluster0.example.net/db"].concat();
        assert!(scan_for_secrets(mongo_uri.as_bytes()).is_err());

        // CRLF PEM private keys.
        let crlf_pem = b"-----BEGIN EC PRIVATE KEY-----\r\nMHcCAQEE...\r\n-----END EC PRIVATE KEY-----\r\n";
        assert!(scan_for_secrets(crlf_pem).is_err());

        // Additional *_key inline credentials.
        assert!(scan_for_secrets(b"secret_key=SuperSecretSigningValue99").is_err());
        assert!(scan_for_secrets(b"aws_secret_access_key=wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY").is_err());
        assert!(scan_for_secrets(b"signing-key: 9a8b7c6d5e4f3a2b1c0d").is_err());

        // Zero false positives on SHA-256 hex digests, UUIDs, normal URLs, git SSH, and templates.
        let benign = b"\
            sha256: e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855\n\
            uuid: 550e8400-e29b-41d4-a716-446655440000\n\
            url: https://example.com/docs/v1?ref=main\n\
            template1: https://user:<password>@example.com/api\n\
            template2: postgres://user:${DB_PASS}@localhost:5432/app\n\
            template3: https://user:********@example.com/api\n\
            git: git@github.com:org/repo.git\n\
            email: dev@example.com\n";
        assert!(
            scan_for_secrets(benign).is_ok(),
            "benign content triggered false positive: {:?}",
            scan_for_secrets(benign)
        );
    }
}
