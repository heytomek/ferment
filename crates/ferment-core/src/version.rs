//! Homebrew's version ordering (`Version` and `PkgVersion` in brew's version.rb).
//!
//! A version string is scanned into tokens. At each position the first
//! matching pattern wins, in this order: alpha (`alpha2`, `a1`), beta
//! (`beta`, `b2`), pre (`pre1`), rc (`rc1`), patch (`p1`), post (`.post1`),
//! number, then letters. Other characters separate tokens.

use std::cmp::Ordering;

#[derive(Debug, Clone, PartialEq, Eq)]
enum Token {
    Null,
    /// Digits without leading zeros, so longer means larger.
    Numeric(String),
    Str(String),
    Alpha(u64, String),
    Beta(u64, String),
    Pre(u64, String),
    Rc(u64, String),
    Patch(u64, String),
    Post(u64, String),
}

fn digits_at(bytes: &[u8], at: usize) -> usize {
    bytes[at..]
        .iter()
        .take_while(|b| b.is_ascii_digit())
        .count()
}

fn starts_with_ci(bytes: &[u8], at: usize, word: &str) -> bool {
    bytes.len() >= at + word.len()
        && bytes[at..at + word.len()].eq_ignore_ascii_case(word.as_bytes())
}

fn rev(text: &str) -> u64 {
    let digits: String = text
        .chars()
        .skip_while(|c| !c.is_ascii_digit())
        .take_while(char::is_ascii_digit)
        .collect();
    digits.parse().unwrap_or(0)
}

/// Try the token patterns at `at` in Homebrew's order; return the token and its length.
fn token_at(text: &str, at: usize) -> Option<(Token, usize)> {
    let bytes = text.as_bytes();
    let composite = |len: usize, make: fn(u64, String) -> Token| {
        let value = text[at..at + len].to_owned();
        Some((make(rev(&value), value), len))
    };
    // alpha[0-9]* | a[0-9]+
    if starts_with_ci(bytes, at, "alpha") {
        return composite(5 + digits_at(bytes, at + 5), Token::Alpha);
    }
    if starts_with_ci(bytes, at, "a") && digits_at(bytes, at + 1) > 0 {
        return composite(1 + digits_at(bytes, at + 1), Token::Alpha);
    }
    // beta[0-9]* | b[0-9]+
    if starts_with_ci(bytes, at, "beta") {
        return composite(4 + digits_at(bytes, at + 4), Token::Beta);
    }
    if starts_with_ci(bytes, at, "b") && digits_at(bytes, at + 1) > 0 {
        return composite(1 + digits_at(bytes, at + 1), Token::Beta);
    }
    if starts_with_ci(bytes, at, "pre") {
        return composite(3 + digits_at(bytes, at + 3), Token::Pre);
    }
    if starts_with_ci(bytes, at, "rc") {
        return composite(2 + digits_at(bytes, at + 2), Token::Rc);
    }
    if starts_with_ci(bytes, at, "p") {
        return composite(1 + digits_at(bytes, at + 1), Token::Patch);
    }
    // .post[0-9]+ where `.` is any character.
    if at + 1 < bytes.len() && starts_with_ci(bytes, at + 1, "post") && digits_at(bytes, at + 5) > 0
    {
        let len =
            text[at..].chars().next().map_or(1, char::len_utf8) + 4 + digits_at(bytes, at + 5);
        if text.is_char_boundary(at + len) {
            return composite(len, Token::Post);
        }
    }
    let digits = digits_at(bytes, at);
    if digits > 0 {
        let value = text[at..at + digits].trim_start_matches('0');
        return Some((Token::Numeric(value.to_owned()), digits));
    }
    let letters = bytes[at..]
        .iter()
        .take_while(|b| b.is_ascii_alphabetic())
        .count();
    if letters > 0 {
        return Some((Token::Str(text[at..at + letters].to_owned()), letters));
    }
    None
}

fn tokenize(text: &str) -> Vec<Token> {
    let mut tokens = Vec::new();
    let mut at = 0;
    while at < text.len() {
        if !text.is_char_boundary(at) {
            at += 1;
            continue;
        }
        match token_at(text, at) {
            Some((token, len)) => {
                tokens.push(token);
                at += len;
            }
            None => at += 1,
        }
    }
    tokens
}

impl Token {
    fn is_numeric(&self) -> bool {
        matches!(self, Token::Numeric(_))
    }

    /// Alpha, beta, pre and rc sort below "nothing" (`1.0rc1 < 1.0`).
    fn below_null(&self) -> bool {
        matches!(
            self,
            Token::Alpha(..) | Token::Beta(..) | Token::Pre(..) | Token::Rc(..)
        )
    }

    fn string_value(&self) -> &str {
        match self {
            Token::Str(v)
            | Token::Alpha(_, v)
            | Token::Beta(_, v)
            | Token::Pre(_, v)
            | Token::Rc(_, v)
            | Token::Patch(_, v)
            | Token::Post(_, v) => v,
            Token::Numeric(_) | Token::Null => "",
        }
    }

    /// Rank of the composite kinds for kind-to-kind comparisons.
    fn composite_rank(&self) -> Option<u8> {
        match self {
            Token::Alpha(..) => Some(0),
            Token::Beta(..) => Some(1),
            Token::Pre(..) => Some(2),
            Token::Rc(..) => Some(3),
            Token::Patch(..) => Some(4),
            Token::Post(..) => Some(4),
            _ => None,
        }
    }

    fn compare(&self, other: &Token) -> Ordering {
        use Token::*;
        match (self, other) {
            (Null, Null) => Ordering::Equal,
            (Null, Numeric(v)) => {
                if v.is_empty() {
                    Ordering::Equal
                } else {
                    Ordering::Less
                }
            }
            (Null, t) => {
                if t.below_null() {
                    Ordering::Greater
                } else {
                    Ordering::Less
                }
            }
            (_, Null) => other.compare(self).reverse(),
            (Numeric(a), Numeric(b)) => a.len().cmp(&b.len()).then_with(|| a.cmp(b)),
            (Numeric(_), _) => Ordering::Greater,
            (_, Numeric(_)) => Ordering::Less,
            (Alpha(a, _), Alpha(b, _))
            | (Beta(a, _), Beta(b, _))
            | (Pre(a, _), Pre(b, _))
            | (Rc(a, _), Rc(b, _))
            | (Patch(a, _), Patch(b, _))
            | (Post(a, _), Post(b, _)) => a.cmp(b),
            _ => {
                // Ordered composite kinds compare by kind (alpha < beta < pre < rc < patch/post).
                if let (Some(a), Some(b)) = (self.composite_rank(), other.composite_rank())
                    && a != b
                    && (a < 4 || b < 4)
                {
                    return a.cmp(&b);
                }
                // Generic string comparison, with pre-release kinds below plain strings.
                if std::mem::discriminant(self) != std::mem::discriminant(other) {
                    if self.below_null() {
                        return Ordering::Less;
                    }
                    if other.below_null() {
                        return Ordering::Greater;
                    }
                }
                self.string_value().cmp(other.string_value())
            }
        }
    }
}

/// A parsed Homebrew version.
#[derive(Debug, Clone)]
pub struct Version {
    text: String,
    tokens: Vec<Token>,
}

impl Version {
    pub fn new(text: &str) -> Version {
        Version {
            text: text.to_owned(),
            tokens: tokenize(text),
        }
    }

    pub fn as_str(&self) -> &str {
        &self.text
    }

    pub fn is_head(&self) -> bool {
        self.text == "HEAD" || self.text.starts_with("HEAD-")
    }

    pub fn compare(&self, other: &Version) -> Ordering {
        if self.text == other.text {
            return Ordering::Equal;
        }
        match (self.is_head(), other.is_head()) {
            (true, false) => return Ordering::Greater,
            (false, true) => return Ordering::Less,
            (true, true) => return Ordering::Equal,
            _ => {}
        }
        let null = Token::Null;
        let (mut l, mut r) = (0, 0);
        let max = self.tokens.len().max(other.tokens.len());
        while l < max || r < max {
            let a = self.tokens.get(l).unwrap_or(&null);
            let b = other.tokens.get(r).unwrap_or(&null);
            if a.compare(b) == Ordering::Equal {
                l += 1;
                r += 1;
            } else if a.is_numeric() && !b.is_numeric() {
                if a.compare(&null) == Ordering::Greater {
                    return Ordering::Greater;
                }
                l += 1;
            } else if !a.is_numeric() && b.is_numeric() {
                if b.compare(&null) == Ordering::Greater {
                    return Ordering::Less;
                }
                r += 1;
            } else {
                return a.compare(b);
            }
        }
        Ordering::Equal
    }

    /// `major.minor`, used by post-install templates.
    pub fn major_minor(&self) -> String {
        let numbers: Vec<&str> = self.text.split(['.', '-', '_']).take(2).collect();
        numbers.join(".")
    }

    pub fn major(&self) -> String {
        self.text
            .split(['.', '-', '_'])
            .next()
            .unwrap_or("")
            .to_owned()
    }
}

/// `version_revision`, such as `1.25.0_2`.
#[derive(Debug, Clone)]
pub struct PkgVersion {
    pub version: Version,
    pub revision: u32,
}

impl PkgVersion {
    pub fn parse(text: &str) -> PkgVersion {
        if let Some((version, revision)) = text.rsplit_once('_')
            && !version.is_empty()
            && !revision.is_empty()
            && revision.bytes().all(|b| b.is_ascii_digit())
        {
            return PkgVersion {
                version: Version::new(version),
                revision: revision.parse().unwrap_or(0),
            };
        }
        PkgVersion {
            version: Version::new(text),
            revision: 0,
        }
    }

    pub fn compare(&self, other: &PkgVersion) -> Ordering {
        self.version
            .compare(&other.version)
            .then(self.revision.cmp(&other.revision))
    }
}

impl std::fmt::Display for PkgVersion {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.revision > 0 {
            write!(f, "{}_{}", self.version.text, self.revision)
        } else {
            f.write_str(&self.version.text)
        }
    }
}

pub fn compare_pkg_versions(a: &str, b: &str) -> Ordering {
    PkgVersion::parse(a).compare(&PkgVersion::parse(b))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lt(a: &str, b: &str) {
        assert_eq!(
            Version::new(a).compare(&Version::new(b)),
            Ordering::Less,
            "{a} < {b}"
        );
        assert_eq!(
            Version::new(b).compare(&Version::new(a)),
            Ordering::Greater,
            "{b} > {a}"
        );
    }

    #[test]
    fn orders_like_homebrew() {
        lt("1.2", "1.10");
        lt("1.0rc1", "1.0");
        lt("1.0alpha", "1.0beta");
        lt("1.0beta2", "1.0rc1");
        lt("1.0", "1.0p1");
        lt("1.0", "1.0.1");
        lt("1.0a1", "1.0");
        lt("2.0", "HEAD");
        lt("1.2.3", "1.2.3.post1");
        lt("2024.01.01", "2024.10.01");
        assert_eq!(
            Version::new("1.0").compare(&Version::new("1.0.0")),
            Ordering::Equal
        );
        assert_eq!(
            Version::new("01").compare(&Version::new("1")),
            Ordering::Equal
        );
    }

    #[test]
    fn pkg_version_compares_revision_last() {
        assert_eq!(
            compare_pkg_versions("1.25.0_2", "1.25.0_1"),
            Ordering::Greater
        );
        assert_eq!(compare_pkg_versions("1.25.0", "1.25.0_1"), Ordering::Less);
        assert_eq!(
            compare_pkg_versions("1.26.0", "1.25.0_9"),
            Ordering::Greater
        );
        assert_eq!(PkgVersion::parse("3.5.0_1").to_string(), "3.5.0_1");
    }
}
