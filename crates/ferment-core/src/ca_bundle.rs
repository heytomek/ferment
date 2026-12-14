//! Native builder for the `cert.pem` that the `ca-certificates` bottle's
//! `libexec/post-install` script writes.
//!
//! The script starts `openssl` four or five times per certificate (and
//! `security verify-cert` per keychain certificate on macOS), which takes
//! seconds. This module produces the same bytes in-process. It reproduces
//! one known version of the script (checked by hash) and returns an error,
//! so that the caller runs the real script, whenever an input is outside the
//! shapes it has been verified against: a certificate that is not plain PEM
//! or not strict DER, a public key that is not RSA or a named NIST curve, a
//! missing system bundle or `openssl` on Linux, and so on.
//!
//! What the script does, and how it is reproduced here:
//!
//! - It splits each PEM bundle with awk into one file per
//!   `-----BEGIN CERTIFICATE-----` .. `-----END CERTIFICATE-----` block and
//!   visits the files with the glob `"$dir"/*.pem`. The glob sorts `1.pem`,
//!   `10.pem`, `2.pem` .. by the collation of the current locale, so the
//!   output order depends on it: byte order for the C locale, and only bash
//!   knows for the others (glibc's `en_US.UTF-8` differs from C). For a
//!   non-C locale, `/bin/bash` sorts empty files with the same names.
//! - A certificate is kept if `openssl` parses it, its SHA-256 fingerprint is
//!   new, and the SHA-256 of its SubjectPublicKeyInfo is not on the exclusion
//!   list; it is appended as its PEM text plus one empty line.
//! - On macOS it first adds keychain certificates that pass three filters:
//!   LibreSSL's `x509 -checkend 0`, `x509 -purpose` reporting
//!   `SSL server CA : Yes`, and `security verify-cert -l -L -p <purpose>
//!   -R offline`. Cases where the native answer is not certain run the real
//!   command for that one certificate.

use anyhow::{Context as _, Result, bail, ensure};
use base64::Engine as _;
use rayon::prelude::*;
use sha2::{Digest as _, Sha256};
use std::collections::HashSet;
use std::io::Write as _;
use std::path::Path;
use std::process::{Command, Stdio};
use x509_cert::Certificate;
use x509_cert::der::asn1::{BitString, ObjectIdentifier};
use x509_cert::der::{Decode as _, Encode as _};

/// SHA-256 of the `libexec/post-install` script that this module reproduces
/// (ca-certificates 2026-12-03). Any other script runs as is.
const KNOWN_SCRIPT_SHA256: &str =
    "da9391b40cabf30802bab7f27cfbdd4292bbc79155a4731e671526351ee24825";

/// SubjectPublicKeyInfo SHA-256 hashes the script drops (AAA Certificate
/// Services and the emSign G3 roots).
const EXCLUDED_SPKI_SHA256: [&str; 3] = [
    "bd153ed7b0434f6886b17bce8bbe84ed340c7132d702a8f4fa318f756ecbd6f3",
    "c619e4780ed8e0abeda24ad732567de4383a7ea941338f6d1a7d1b49ac792fe9",
    "8d417db2dd8bf5e3084d1e3f196d583849d81bdd4c00c70b9d39369e96b8c782",
];

const BEGIN: &[u8] = b"-----BEGIN CERTIFICATE-----";
const END: &[u8] = b"-----END CERTIFICATE-----";

const RSA_ENCRYPTION: ObjectIdentifier = ObjectIdentifier::new_unwrap("1.2.840.113549.1.1.1");
const EC_PUBLIC_KEY: ObjectIdentifier = ObjectIdentifier::new_unwrap("1.2.840.10045.2.1");
const SECP256R1: ObjectIdentifier = ObjectIdentifier::new_unwrap("1.2.840.10045.3.1.7");
const SECP384R1: ObjectIdentifier = ObjectIdentifier::new_unwrap("1.3.132.0.34");
const SECP521R1: ObjectIdentifier = ObjectIdentifier::new_unwrap("1.3.132.0.35");

/// Whether `script` is the version of the post-install script this module
/// reproduces byte for byte.
pub fn is_known_script(script: &Path) -> bool {
    std::fs::read(script).is_ok_and(|bytes| {
        Sha256::digest(&bytes)
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>()
            == KNOWN_SCRIPT_SHA256
    })
}

/// Build `destination` from the Mozilla bundle `source` (plus the system
/// trust store) exactly as the known post-install script does. An error
/// means the inputs are outside what this module reproduces; the caller then
/// runs the script, which overwrites anything left behind.
pub fn build(source: &Path, destination: &Path) -> Result<()> {
    let mozilla = std::fs::read(source).with_context(|| {
        format!(
            "read the Mozilla CA bundle {}; reinstall ca-certificates to restore it",
            source.display()
        )
    })?;
    let mut bundle = Bundle::default();
    if cfg!(target_os = "macos") {
        // System.keychain holds admin-installed certificates (checked with the
        // SSL policy); SystemRootCertificates.keychain holds Apple's roots.
        let keychains = [
            ("/Library/Keychains/System.keychain", "ssl"),
            (
                "/System/Library/Keychains/SystemRootCertificates.keychain",
                "basic",
            ),
        ];
        let exports = keychains
            .par_iter()
            .map(|(keychain, _)| {
                let output = Command::new("/usr/bin/security")
                    .args(["find-certificate", "-a", "-p", keychain])
                    .stderr(Stdio::inherit())
                    .output()
                    .context("run /usr/bin/security find-certificate")?;
                ensure!(
                    output.status.success(),
                    "`security find-certificate -a -p {keychain}` failed with {}",
                    output.status
                );
                split_certificates(&output.stdout)
            })
            .collect::<Result<Vec<_>>>()?;
        let mozilla = split_certificates(&mozilla)?;
        let longest = exports.iter().map(Vec::len).max().unwrap_or(0);
        // The glob order only matters for the output, so bash sorts names
        // while the keychain certificates are checked.
        let (rank, verdicts) = rayon::join(
            || glob_rank(longest.max(mozilla.len())),
            || {
                keychains
                    .par_iter()
                    .zip(exports.par_iter())
                    .map(|((_, purpose), blocks)| {
                        blocks
                            .par_iter()
                            .map(|block| {
                                let certificate = Parsed::new(block)?;
                                let trusted = keychain_trusts(block, &certificate, purpose)?;
                                Ok(trusted.then_some(certificate))
                            })
                            .collect::<Result<Vec<_>>>()
                    })
                    .collect::<Result<Vec<_>>>()
            },
        );
        let rank = rank?;
        for (blocks, verdicts) in exports.iter().zip(verdicts?) {
            for index in glob_sorted(blocks.len(), &rank) {
                if let Some(certificate) = &verdicts[index] {
                    bundle.append(&blocks[index], certificate);
                }
            }
        }
        for index in glob_sorted(mozilla.len(), &rank) {
            bundle.append(&mozilla[index], &Parsed::new(&mozilla[index])?);
        }
    } else {
        let Some(system) = [
            "/etc/ssl/certs/ca-certificates.crt",
            "/etc/pki/ca-trust/extracted/pem/tls-ca-bundle.pem",
            "/etc/ssl/ca-bundle.pem",
        ]
        .into_iter()
        .find(|path| {
            std::fs::File::open(path)
                .and_then(|file| file.metadata())
                .is_ok_and(|meta| meta.is_file())
        }) else {
            bail!("no readable system CA bundle; the script's Mozilla-only branch runs instead");
        };
        // `command -v openssl`: the script only parses certificates when it
        // finds one, and an empty PATH entry means the current directory.
        let path = std::env::var_os("PATH")
            .context("PATH is not set; the script would search bash's default PATH instead")?;
        let has_openssl = std::env::split_paths(&path).any(|dir| {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::metadata(dir.join("openssl"))
                .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
        });
        ensure!(
            has_openssl,
            "no `openssl` on PATH; the script's Mozilla-only branch runs instead"
        );
        let system_blocks =
            split_certificates(&std::fs::read(system).with_context(|| format!("read {system}"))?)?;
        let mozilla = split_certificates(&mozilla)?;
        let rank = glob_rank(system_blocks.len().max(mozilla.len()))?;
        for blocks in [&system_blocks, &mozilla] {
            for index in glob_sorted(blocks.len(), &rank) {
                bundle.append(&blocks[index], &Parsed::new(&blocks[index])?);
            }
        }
    }

    let directory = destination.parent().with_context(|| {
        format!(
            "the CA bundle destination {} has no parent directory; pass a file path",
            destination.display()
        )
    })?;
    std::fs::create_dir_all(directory)
        .with_context(|| format!("create {}", directory.display()))?;
    let mut file = tempfile::Builder::new()
        .prefix(".ca-certificates.")
        .tempfile_in(directory)
        .with_context(|| format!("create a temporary file in {}", directory.display()))?;
    file.write_all(&bundle.text)?;
    {
        use std::os::unix::fs::PermissionsExt as _;
        file.as_file()
            .set_permissions(std::fs::Permissions::from_mode(0o644))?;
    }
    file.persist(destination)
        .with_context(|| format!("replace {}", destination.display()))?;
    Ok(())
}

/// The certificates the operating system trusts for TLS servers, as PEM: on
/// macOS the keychain roots and admin-installed certificates (MDM profiles,
/// corporate proxies) that pass the same checks as [`build`]; on Linux the
/// system CA bundle. Tools with their own TLS stack, such as git, use it.
pub fn os_trusted_pem() -> Result<Vec<u8>> {
    let mut bundle = Bundle::default();
    if cfg!(target_os = "macos") {
        let keychains = [
            (
                "/System/Library/Keychains/SystemRootCertificates.keychain",
                "basic",
            ),
            ("/Library/Keychains/System.keychain", "ssl"),
        ];
        for (keychain, purpose) in keychains {
            let output = Command::new("/usr/bin/security")
                .args(["find-certificate", "-a", "-p", keychain])
                .stderr(Stdio::null())
                .output()
                .context("run /usr/bin/security find-certificate")?;
            ensure!(
                output.status.success(),
                "`security find-certificate -a -p {keychain}` failed with {}",
                output.status
            );
            let blocks = split_certificates(&output.stdout)?;
            let trusted: Vec<Option<Parsed>> = blocks
                .par_iter()
                .map(|block| {
                    // A certificate this module cannot check is left out.
                    let certificate = Parsed::new(block).ok()?;
                    keychain_trusts(block, &certificate, purpose)
                        .ok()?
                        .then_some(certificate)
                })
                .collect();
            for (block, certificate) in blocks.iter().zip(&trusted) {
                if let Some(certificate) = certificate {
                    bundle.append(block, certificate);
                }
            }
        }
    } else {
        let system = [
            "/etc/ssl/certs/ca-certificates.crt",
            "/etc/pki/ca-trust/extracted/pem/tls-ca-bundle.pem",
            "/etc/ssl/ca-bundle.pem",
            "/etc/ssl/cert.pem",
        ]
        .into_iter()
        .find_map(|path| std::fs::read(path).ok())
        .context("no readable system CA bundle in /etc/ssl or /etc/pki")?;
        bundle.text = system;
        if !bundle.text.ends_with(b"\n") {
            bundle.text.push(b'\n');
        }
    }
    ensure!(
        !bundle.text.is_empty(),
        "the operating system trusts no certificates that ferment can read"
    );
    Ok(bundle.text)
}

/// The output bundle and the fingerprints already in it.
#[derive(Default)]
struct Bundle {
    text: Vec<u8>,
    seen: HashSet<[u8; 32]>,
}

impl Bundle {
    /// The script's `append_unique_certificate`: the fingerprint check comes
    /// first, and an excluded key does not record its fingerprint.
    fn append(&mut self, block: &[u8], certificate: &Parsed) {
        if !certificate.excluded && self.seen.insert(certificate.fingerprint) {
            self.text.extend_from_slice(block);
            self.text.push(b'\n');
        }
    }
}

/// A certificate that every `openssl` the script may use accepts, with the
/// two hashes the script computes from it.
struct Parsed {
    der: Vec<u8>,
    certificate: Certificate,
    fingerprint: [u8; 32],
    excluded: bool,
}

impl Parsed {
    /// Parse one block from [`split_certificates`]. Accept only what is
    /// certain to parse with OpenSSL and LibreSSL as well: plain PEM lines,
    /// strict DER, and an RSA or P-256/P-384/P-521 key that aws-lc accepts.
    fn new(block: &[u8]) -> Result<Self> {
        let text = block.strip_suffix(b"\n").unwrap_or(block);
        let lines: Vec<&[u8]> = text.split(|&byte| byte == b'\n').collect();
        // Body lines are 64 characters, the last one 1 to 64, as every PEM
        // writer produces; other wrappings are left to the script's openssl.
        let body_end = lines.len().saturating_sub(1);
        let plain = lines.len() >= 3
            && lines[0] == BEGIN
            && lines[body_end] == END
            && lines[1..body_end].iter().enumerate().all(|(index, line)| {
                let last = index + 2 == body_end;
                (if last {
                    (1..=64).contains(&line.len())
                } else {
                    line.len() == 64
                }) && line
                    .iter()
                    .all(|&byte| byte.is_ascii_alphanumeric() || b"+/=".contains(&byte))
            });
        ensure!(
            plain,
            "a certificate block is not plain 64-column PEM: {}",
            String::from_utf8_lossy(&block[..block.len().min(80)])
        );
        let der = base64::engine::general_purpose::STANDARD
            .decode(lines[1..lines.len() - 1].concat())
            .context("decode the base64 body of a certificate")?;
        let certificate = Certificate::from_der(&der).context("parse a certificate as DER")?;
        let spki = certificate.tbs_certificate().subject_public_key_info();
        let parameters = spki.algorithm.parameters.as_ref();
        let algorithm: &'static dyn aws_lc_rs::signature::VerificationAlgorithm = if spki
            .algorithm
            .oid
            == RSA_ENCRYPTION
            && parameters.is_some_and(|any| any.is_null())
        {
            &aws_lc_rs::signature::RSA_PKCS1_1024_8192_SHA256_FOR_LEGACY_USE_ONLY
        } else if spki.algorithm.oid == EC_PUBLIC_KEY {
            match parameters.and_then(|any| any.decode_as::<ObjectIdentifier>().ok()) {
                Some(SECP256R1) => &aws_lc_rs::signature::ECDSA_P256_SHA256_ASN1,
                Some(SECP384R1) => &aws_lc_rs::signature::ECDSA_P384_SHA384_ASN1,
                Some(SECP521R1) => &aws_lc_rs::signature::ECDSA_P521_SHA512_ASN1,
                _ => bail!("a certificate has an EC key on a curve other than P-256/384/521"),
            }
        } else {
            bail!(
                "a certificate has a {} public key; only RSA and EC are handled",
                spki.algorithm.oid
            );
        };
        let key = spki
            .subject_public_key
            .as_bytes()
            .context("a certificate's public key is not a whole number of bytes")?;
        aws_lc_rs::signature::ParsedPublicKey::new(algorithm, key)
            .map_err(|error| anyhow::anyhow!("a certificate's public key is invalid: {error}"))?;
        let spki_hash: String = Sha256::digest(spki.to_der()?)
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        Ok(Self {
            fingerprint: Sha256::digest(&der).into(),
            excluded: EXCLUDED_SPKI_SHA256.contains(&spki_hash.as_str()),
            der,
            certificate,
        })
    }
}

/// The script's awk splitter: every line from one containing the BEGIN
/// marker to the next line containing the END marker, each followed by a
/// newline. A new BEGIN restarts the block; an unfinished block is dropped.
fn split_certificates(input: &[u8]) -> Result<Vec<Vec<u8>>> {
    ensure!(
        !input.contains(&0),
        "a CA bundle contains a NUL byte, which awk implementations treat differently"
    );
    let input = input.strip_suffix(b"\n").unwrap_or(input);
    let mut blocks = Vec::new();
    let mut current: Option<Vec<u8>> = None;
    if input.is_empty() {
        return Ok(blocks);
    }
    for line in input.split(|&byte| byte == b'\n') {
        if memchr::memmem::find(line, BEGIN).is_some() {
            current = Some(Vec::new());
        }
        if let Some(block) = current.as_mut() {
            block.extend_from_slice(line);
            block.push(b'\n');
            if memchr::memmem::find(line, END).is_some() {
                blocks.extend(current.take());
            }
        }
    }
    Ok(blocks)
}

/// `rank[i]` is the position of `<i + 1>.pem` when bash expands
/// `"$dir"/*.pem` over `1.pem` ..`<count>.pem` in the current locale.
fn glob_rank(count: usize) -> Result<Vec<usize>> {
    let locale = ["LC_ALL", "LC_COLLATE", "LANG"]
        .into_iter()
        .find_map(|name| std::env::var(name).ok().filter(|value| !value.is_empty()));
    let order: Vec<usize> = if matches!(locale.as_deref(), None | Some("C" | "POSIX")) {
        let mut names: Vec<(String, usize)> =
            (0..count).map(|i| (format!("{}.pem", i + 1), i)).collect();
        names.sort();
        names.into_iter().map(|(_, i)| i).collect()
    } else if count == 0 {
        Vec::new()
    } else {
        let directory = tempfile::tempdir().context("create a directory to sort names in")?;
        let output = Command::new("/bin/bash")
            .args([
                "-c",
                r#"for ((i = 1; i <= $2; i++)); do : >"$1/$i.pem"; done
                   for f in "$1"/*.pem; do f=${f##*/}; printf '%s\n' "${f%.pem}"; done"#,
                "bash",
            ])
            .arg(directory.path())
            .arg(count.to_string())
            .stderr(Stdio::null())
            .output()
            .context("run /bin/bash to learn the glob order")?;
        ensure!(
            output.status.success(),
            "/bin/bash failed to list the glob order: {}",
            output.status
        );
        String::from_utf8_lossy(&output.stdout)
            .lines()
            .map(|line| {
                line.parse::<usize>()
                    .ok()
                    .and_then(|number| number.checked_sub(1))
                    .with_context(|| {
                        format!(
                            "/bin/bash listed `{line}` instead of a name from 1.pem..{count}.pem"
                        )
                    })
            })
            .collect::<Result<_>>()?
    };
    let mut rank = vec![usize::MAX; count];
    for (position, &index) in order.iter().enumerate() {
        ensure!(
            index < count && rank[index] == usize::MAX,
            "the glob order from /bin/bash is not a permutation of 1..{count}"
        );
        rank[index] = position;
    }
    ensure!(
        order.len() == count,
        "the glob order from /bin/bash lists {} of {count} names",
        order.len()
    );
    Ok(rank)
}

/// Indices `0..count` in the order the script's glob visits the numbered
/// files of one split bundle.
fn glob_sorted(count: usize, rank: &[usize]) -> Vec<usize> {
    let mut indices: Vec<usize> = (0..count).collect();
    indices.sort_by_key(|&index| rank[index]);
    indices
}

/// Run `/usr/bin/openssl x509 -inform pem <args>` on one PEM block, as the
/// script does for keychain certificates that the native checks cannot
/// decide; returns the exit status and standard output.
fn libressl(block: &[u8], args: &[&str]) -> Result<(bool, Vec<u8>)> {
    let mut child = Command::new("/usr/bin/openssl")
        .args(["x509", "-inform", "pem"])
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .context("run /usr/bin/openssl")?;
    child
        .stdin
        .take()
        .context("open the standard input of /usr/bin/openssl")?
        .write_all(block)?;
    let output = child.wait_with_output()?;
    Ok((output.status.success(), output.stdout))
}

/// The three filters of the script's `append_keychain`.
fn keychain_trusts(block: &[u8], parsed: &Parsed, purpose: &str) -> Result<bool> {
    use x509_cert::time::Time;
    let tbs = parsed.certificate.tbs_certificate();

    // `x509 -checkend 0`: notAfter must be later than now. LibreSSL rejects
    // a GeneralizedTime before 2050 as invalid (RFC 5280); leave every
    // GeneralizedTime to it.
    let unexpired = match tbs.validity().not_after {
        Time::UtcTime(time) => {
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)?
                .as_secs();
            time.to_unix_duration().as_secs() > now
        }
        Time::GeneralTime(_) => libressl(block, &["-checkend", "0", "-noout"])?.0,
    };
    if !unexpired {
        return Ok(false);
    }

    let server_ca = match ssl_server_ca(tbs) {
        Some(answer) => answer,
        None => {
            let (success, stdout) = libressl(block, &["-purpose", "-noout"])?;
            success && memchr::memmem::find(&stdout, b"SSL server CA : Yes").is_some()
        }
    };
    if !server_ca {
        return Ok(false);
    }

    // `security verify-cert -l -L -c <file> -p <purpose> -R offline`.
    if purpose == "basic" {
        verify_basic(&parsed.der)
    } else {
        let mut file = tempfile::NamedTempFile::new()?;
        file.write_all(block)?;
        let status = Command::new("/usr/bin/security")
            .args(["verify-cert", "-l", "-L", "-c"])
            .arg(file.path())
            .args(["-p", purpose, "-R", "offline"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .context("run /usr/bin/security verify-cert")?;
        Ok(status.success())
    }
}

/// `x509 -purpose | grep "SSL server CA : Yes"`: LibreSSL 3.3.6's
/// `check_purpose_ssl_server(ca = 1)` (an extended key usage without
/// serverAuth or SGC rejects; then `check_ca`). Decided natively only for a
/// v3 certificate without duplicate extensions and without a Netscape
/// certificate type; `None` leaves the certificate to LibreSSL itself.
fn ssl_server_ca(tbs: &x509_cert::TbsCertificate) -> Option<bool> {
    if tbs.version() != x509_cert::certificate::Version::V3 {
        return None;
    }
    let extensions = tbs.extensions().map(|list| list.as_slice()).unwrap_or(&[]);
    let mut ids = HashSet::new();
    if !extensions
        .iter()
        .all(|extension| ids.insert(extension.extn_id))
    {
        return None;
    }
    let find = |oid: &str| {
        let oid = ObjectIdentifier::new(oid).ok()?;
        extensions
            .iter()
            .find(|extension| extension.extn_id == oid)
            .map(|extension| extension.extn_value.as_bytes())
    };
    if find("2.16.840.1.113730.1.1").is_some() {
        return None;
    }
    if let Some(value) = find("2.5.29.37") {
        let usages = x509_cert::ext::pkix::ExtendedKeyUsage::from_der(value).ok()?;
        // serverAuth, Microsoft SGC, Netscape SGC.
        let accepted = [
            "1.3.6.1.5.5.7.3.1",
            "1.3.6.1.4.1.311.10.3.3",
            "2.16.840.1.113730.4.1",
        ];
        if !usages
            .0
            .iter()
            .any(|usage| accepted.contains(&usage.to_string().as_str()))
        {
            return Some(false);
        }
    }
    let key_usage = find("2.5.29.15");
    if let Some(value) = key_usage {
        // LibreSSL reads the first byte; keyCertSign is 0x04 there.
        let bits = BitString::from_der(value).ok()?;
        if bits.raw_bytes().first().is_none_or(|byte| byte & 0x04 == 0) {
            return Some(false);
        }
    }
    match find("2.5.29.19") {
        Some(value) => Some(
            x509_cert::ext::pkix::BasicConstraints::from_der(value)
                .ok()?
                .ca,
        ),
        // check_ca returns 4 (a CA) when keyUsage allows certificate signing.
        None => Some(key_usage.is_some()),
    }
}

/// In-process `security verify-cert -l -L -c <cert> -p basic -R offline`.
/// The tool builds the basic X.509 policy plus a revocation policy with
/// network access disabled (`-R offline`), and passes its action flags
/// (`-l` sets LEAF_IS_CA, `-L` clears FETCH_CERT_FROM_NET) to
/// SecTrustSetParameters, which forwards them to SecTrustSetOptions. Success
/// is a result of Unspecified or Proceed, as with SecTrustEvaluateWithError.
#[cfg(target_os = "macos")]
fn verify_basic(der: &[u8]) -> Result<bool> {
    use security_framework::certificate::SecCertificate;
    use security_framework::policy::{RevocationPolicy, SecPolicy};
    use security_framework::trust::{SecTrust, TrustOptions};
    let certificate = SecCertificate::from_der(der)?;
    let policies = [
        SecPolicy::create_x509(),
        SecPolicy::create_revocation(RevocationPolicy::NETWORK_ACCESS_DISABLED)?,
    ];
    let mut trust = SecTrust::create_with_certificates(&[certificate], &policies)?;
    trust.set_options(TrustOptions::LEAF_IS_CA)?;
    Ok(trust.evaluate_with_error().is_ok())
}

#[cfg(not(target_os = "macos"))]
fn verify_basic(_der: &[u8]) -> Result<bool> {
    bail!("keychain trust evaluation exists only on macOS")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    const AAA: &[u8] = include_bytes!("../tests/fixtures/ca-bundle/aaa-certificate-services.pem");
    const EMSIGN: &[u8] = include_bytes!("../tests/fixtures/ca-bundle/emsign-ecc-root-ca-g3.pem");
    const COMODO_ECC: &[u8] =
        include_bytes!("../tests/fixtures/ca-bundle/comodo-ecc-certification-authority.pem");

    /// The awk program of the script's `split_certificates`.
    const AWK_SPLIT: &str = r#"
        /-----BEGIN CERTIFICATE-----/ { certificate = ""; writing_certificate = 1 }
        writing_certificate { certificate = certificate $0 ORS }
        /-----END CERTIFICATE-----/ && writing_certificate {
          output_file = output_dir "/" ++certificate_count ".pem"
          printf "%s", certificate > output_file
          close(output_file)
          writing_certificate = 0
        }"#;

    #[test]
    fn split_matches_the_scripts_awk_program() {
        let input = b"# -----BEGIN CERTIFICATE----- in a comment\nignored\n\
            -----BEGIN CERTIFICATE-----\nAAAA\n-----BEGIN CERTIFICATE-----\nBBBB\n\
            -----END CERTIFICATE-----\noutside\n-----END CERTIFICATE-----\n\
            x -----BEGIN CERTIFICATE----- -----END CERTIFICATE-----\n\
            -----BEGIN CERTIFICATE-----\r\nCC\xc3\xa9C\n-----END CERTIFICATE-----\n\
            -----BEGIN CERTIFICATE-----\nDDDD\n-----END CERTIFICATE-----\n\
            -----BEGIN CERTIFICATE-----\nunfinished\n";
        for input in [&input[..], input.strip_suffix(b"\n").unwrap(), b"", b"\n"] {
            let directory = tempfile::tempdir().unwrap();
            let file = directory.path().join("input.pem");
            std::fs::write(&file, input).unwrap();
            let status = Command::new("awk")
                .arg("-v")
                .arg(format!("output_dir={}", directory.path().display()))
                .arg(AWK_SPLIT)
                .arg(&file)
                .status()
                .unwrap();
            assert!(status.success());
            let mut expected = Vec::new();
            while let Ok(block) =
                std::fs::read(directory.path().join(format!("{}.pem", expected.len() + 1)))
            {
                expected.push(block);
            }
            assert_eq!(split_certificates(input).unwrap(), expected);
        }
    }

    #[test]
    fn bundle_keeps_first_copies_and_drops_excluded_keys() {
        let blocks = split_certificates(&[AAA, COMODO_ECC, EMSIGN, COMODO_ECC].concat()).unwrap();
        assert_eq!(blocks.len(), 4);
        let mut bundle = Bundle::default();
        for block in &blocks {
            bundle.append(block, &Parsed::new(block).unwrap());
        }
        assert_eq!(bundle.text, [COMODO_ECC, b"\n"].concat());
        for root in [AAA, EMSIGN, COMODO_ECC] {
            let parsed = Parsed::new(root).unwrap();
            assert_eq!(
                ssl_server_ca(parsed.certificate.tbs_certificate()),
                Some(true)
            );
        }
    }

    #[test]
    fn unusual_blocks_are_left_to_the_script() {
        let text = String::from_utf8(COMODO_ECC.to_vec()).unwrap();
        let crlf = text.replace('\n', "\r\n");
        let header = text.replacen('\n', "\nProc-Type: 4,ENCRYPTED\n", 1);
        let mut lines: Vec<&str> = text.lines().collect();
        let long = format!("{}{}", lines[1], lines[2]);
        let mut joined = lines.clone();
        joined.splice(1..3, [long.as_str()]);
        let joined = joined.join("\n") + "\n";
        let body: String = lines[1..lines.len() - 1].concat();
        let rewrapped = body
            .as_bytes()
            .chunks(60)
            .map(|chunk| String::from_utf8_lossy(chunk) + "\n")
            .collect::<String>();
        let narrow = format!("{}\n{rewrapped}{}\n", lines[0], lines[lines.len() - 1]);
        lines.remove(2);
        let short = lines.join("\n") + "\n";
        for variant in [crlf, header, joined, narrow, short] {
            let blocks = split_certificates(variant.as_bytes()).unwrap();
            assert_eq!(blocks.len(), 1);
            assert!(Parsed::new(&blocks[0]).is_err(), "accepted:\n{variant}");
        }
        assert!(split_certificates(b"a\0b").is_err());
    }

    #[test]
    fn glob_rank_is_a_permutation() {
        for count in [0, 1, 9, 10, 11, 150] {
            let mut rank = glob_rank(count).unwrap();
            rank.sort_unstable();
            assert_eq!(rank, (0..count).collect::<Vec<_>>());
        }
    }

    fn keg() -> PathBuf {
        PathBuf::from(
            std::env::var_os("FERMENT_CA_KEG")
                .expect("set FERMENT_CA_KEG to <prefix>/opt/ca-certificates of a scratch install"),
        )
    }

    /// Byte comparison with the real script. Install ca-certificates into a
    /// scratch prefix with `fm`, then run
    ///
    ///     FERMENT_CA_KEG=<prefix>/opt/ca-certificates \
    ///       cargo nextest run -p ferment-core --release --run-ignored only --no-capture ca_bundle
    #[test]
    #[ignore = "runs the real ca-certificates script; set FERMENT_CA_KEG"]
    fn output_matches_the_script() {
        let script = keg().join("libexec/post-install");
        let source = keg().join("share/ca-certificates/cacert.pem");
        assert!(is_known_script(&script), "{} changed", script.display());
        let directory = tempfile::tempdir().unwrap();
        let by_script = directory.path().join("script/cert.pem");
        let native = directory.path().join("native/cert.pem");
        let started = std::time::Instant::now();
        let status = Command::new(&script)
            .arg(&source)
            .arg(&by_script)
            .status()
            .unwrap();
        let script_time = started.elapsed();
        assert!(status.success());
        let started = std::time::Instant::now();
        build(&source, &native).unwrap();
        let native_time = started.elapsed();
        let expected = std::fs::read(&by_script).unwrap();
        let actual = std::fs::read(&native).unwrap();
        eprintln!(
            "script {script_time:.1?}, native {native_time:.1?}, {} bytes, {} certificates",
            actual.len(),
            split_certificates(&actual).unwrap().len()
        );
        assert!(
            expected == actual,
            "the native bundle differs from the script's"
        );
        use std::os::unix::fs::PermissionsExt as _;
        let mode = std::fs::metadata(&native).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o644);
    }

    /// Certificate-by-certificate comparison with the commands the script
    /// runs: parsing and the SPKI hash with its `openssl`, and on macOS the
    /// keychain filters for every certificate of both keychains and of the
    /// Mozilla bundle. Same environment variable as above.
    #[test]
    #[ignore = "runs openssl and security per certificate; set FERMENT_CA_KEG"]
    fn certificates_match_the_scripts_commands() {
        let source = keg().join("share/ca-certificates/cacert.pem");
        let mut corpus = split_certificates(&std::fs::read(source).unwrap()).unwrap();
        let openssl = if cfg!(target_os = "macos") {
            for keychain in [
                "/Library/Keychains/System.keychain",
                "/System/Library/Keychains/SystemRootCertificates.keychain",
            ] {
                let output = Command::new("/usr/bin/security")
                    .args(["find-certificate", "-a", "-p", keychain])
                    .output()
                    .unwrap();
                corpus.extend(split_certificates(&output.stdout).unwrap());
            }
            "/usr/bin/openssl"
        } else {
            let system = std::fs::read("/etc/ssl/certs/ca-certificates.crt").unwrap();
            corpus.extend(split_certificates(&system).unwrap());
            "openssl"
        };
        let directory = tempfile::tempdir().unwrap();
        let shell = |script: &str, file: &Path| {
            Command::new("/bin/bash")
                .args(["-c", &format!("set -o pipefail; {script}"), "bash", openssl])
                .arg(file)
                .output()
                .unwrap()
                .status
                .success()
        };
        // Certificates verify-cert rejects, to show both answers were compared.
        let untrusted = std::sync::atomic::AtomicUsize::new(0);
        let mismatches: Vec<String> = corpus
            .par_iter()
            .enumerate()
            .flat_map_iter(|(index, block)| {
                let file = directory.path().join(format!("{index}.pem"));
                std::fs::write(&file, block).unwrap();
                let parsed = match Parsed::new(block) {
                    Ok(parsed) => parsed,
                    Err(error) => return vec![format!("{index}: not handled: {error:#}")],
                };
                let spki: String = Sha256::digest(
                    parsed
                        .certificate
                        .tbs_certificate()
                        .subject_public_key_info()
                        .to_der()
                        .unwrap(),
                )
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect();
                let mut mismatches = Vec::new();
                let fingerprint = r#""$1" x509 -inform pem -fingerprint -sha256 -noout <"$2""#;
                let spki_matches = format!(
                    r#"[[ "$("$1" x509 -inform pem -pubkey -noout <"$2" | "$1" pkey -pubin -outform der | "$1" dgst -sha256 -r)" == "{spki} *stdin" ]]"#
                );
                if !shell(fingerprint, &file) || !shell(&spki_matches, &file) {
                    mismatches.push(format!("{index}: openssl reads it differently"));
                }
                if cfg!(target_os = "macos") {
                    let purpose = r#""$1" x509 -inform pem -purpose -noout <"$2" 2>/dev/null | grep -Fq "SSL server CA : Yes""#;
                    let native = ssl_server_ca(parsed.certificate.tbs_certificate());
                    if native.is_some_and(|native| native != shell(purpose, &file)) {
                        mismatches.push(format!("{index}: purpose differs"));
                    }
                    let verify = r#"/usr/bin/security verify-cert -l -L -c "$2" -p basic -R offline &>/dev/null"#;
                    let trusted = verify_basic(&parsed.der).unwrap();
                    if !trusted {
                        untrusted.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    }
                    if trusted != shell(verify, &file) {
                        mismatches.push(format!("{index}: verify-cert basic differs"));
                    }
                    let filters = format!(
                        r#""$1" x509 -inform pem -checkend 0 -noout <"$2" &>/dev/null && {{ {purpose}; }} && {verify}"#
                    );
                    if keychain_trusts(block, &parsed, "basic").unwrap() != shell(&filters, &file) {
                        mismatches.push(format!("{index}: keychain filters differ"));
                    }
                }
                mismatches
            })
            .collect();
        eprintln!(
            "{} certificates compared, {} rejected by verify-cert",
            corpus.len(),
            untrusted.into_inner()
        );
        assert!(mismatches.is_empty(), "{mismatches:#?}");
    }
}
