//! `vulns`: check installed formulae against Homebrew's advisory database.

use super::Ctx;
use crate::args::Args;
use anyhow::{Result, bail};
use ferment_core::advisories::{self, Advisories, Finding};
use ferment_core::cellar;
use ferment_core::ui;
use serde_json::{Value, json};

pub fn vulns(ctx: &mut Ctx, args: &mut Args) -> Result<u8> {
    let json_output = args.flag(&["--json"]);
    let named = args.named()?;
    let paths = ctx.config.paths.clone();
    let installed = cellar::installed_formulae(&paths);
    let names = if named.is_empty() {
        installed
    } else {
        for name in &named {
            if !installed.contains(name) {
                bail!(
                    "{name} is not installed.\nRun `fm list --formula` to see installed formulae, or `fm install {name}` first"
                );
            }
        }
        named.clone()
    };

    if advisories::needs_refresh(&ctx.config) {
        let refreshed = ferment_core::runtime()
            .and_then(|runtime| runtime.block_on(advisories::refresh(&ctx.config)));
        if let Err(error) = refreshed {
            if !advisories::file_path(&ctx.config).exists() {
                return Err(error);
            }
            ui::warn(&format!(
                "could not update the advisory database, using the cached copy: {error:#}"
            ));
        }
    }
    let database = Advisories::open(&ctx.config)?;

    // Advisories cover homebrew/core formulae only.
    let mut checked = 0;
    let mut report: Vec<(String, String, Vec<Finding>)> = Vec::new();
    for name in &names {
        let Some(keg) = cellar::current_keg(&paths, name) else {
            continue;
        };
        let tap = keg
            .receipt()
            .and_then(|receipt| receipt.tap().map(str::to_owned));
        if tap.as_deref().is_some_and(|tap| tap != "homebrew/core") {
            if !named.is_empty() {
                ui::warn(&format!(
                    "{name} comes from {}; the advisory database covers homebrew/core formulae only",
                    tap.unwrap_or_default()
                ));
            }
            continue;
        }
        checked += 1;
        let findings: Vec<Finding> = database
            .for_formula(name)?
            .iter()
            .filter_map(|advisory| advisories::evaluate(advisory, name, &keg.version))
            .collect();
        if !findings.is_empty() {
            report.push((name.clone(), keg.version.clone(), findings));
        }
    }

    if json_output {
        let out: Vec<Value> = report
            .iter()
            .map(|(name, version, findings)| {
                let vulnerabilities: Vec<Value> = findings
                    .iter()
                    .map(|finding| {
                        let advisory = &finding.advisory;
                        let specific = advisory
                            .affected
                            .iter()
                            .find_map(|affected| affected.ecosystem_specific.clone())
                            .unwrap_or(Value::Null);
                        json!({
                            "id": advisory.id,
                            "upstream": advisory.upstream.iter().chain(&advisory.aliases).collect::<Vec<_>>(),
                            "summary": advisory.summary,
                            "severity": advisory.severity,
                            "fixed": finding.fixed,
                            "fix": specific.get("fix").cloned().unwrap_or(Value::Null),
                            "resource": specific.get("resource_purl").or_else(|| specific.get("resource")).cloned().unwrap_or(Value::Null),
                            "references": advisory.references.iter().map(|reference| &reference.url).collect::<Vec<_>>(),
                        })
                    })
                    .collect();
                json!({"name": name, "version": version, "vulnerabilities": vulnerabilities})
            })
            .collect();
        println!("{}", serde_json::to_string_pretty(&out)?);
        return Ok(u8::from(!report.is_empty()));
    }

    let total: usize = report.iter().map(|(_, _, findings)| findings.len()).sum();
    for (name, version, findings) in &report {
        let noun = if findings.len() == 1 {
            "vulnerability"
        } else {
            "vulnerabilities"
        };
        ui::ohai(&format!("{name} {version}: {} {noun}", findings.len()));
        for finding in findings {
            let advisory = &finding.advisory;
            let upstream: Vec<&str> = advisory
                .upstream
                .iter()
                .chain(&advisory.aliases)
                .map(String::as_str)
                .collect();
            if upstream.is_empty() {
                println!("{}", advisory.id);
            } else {
                println!("{} ({})", advisory.id, upstream.join(", "));
            }
            if let Some(summary) = advisory.summary.as_deref().filter(|text| !text.is_empty()) {
                println!("  {}", summary.trim());
            }
            for severity in &advisory.severity {
                println!("  Severity: {}", severity.score);
            }
            let resource = advisory.affected.iter().find_map(|affected| {
                let specific = affected.ecosystem_specific.as_ref()?;
                specific
                    .get("resource_purl")
                    .or_else(|| specific.get("resource"))?
                    .as_str()
                    .map(str::to_owned)
            });
            if let Some(resource) = resource {
                println!("  Affected resource: {resource}");
            }
            match &finding.fixed {
                Some(fixed) => println!("  Fixed in: {fixed} (run `fm upgrade {name}`)"),
                None => println!("  Fixed in: no fixed version yet"),
            }
        }
        println!();
    }
    if report.is_empty() {
        println!(
            "No known vulnerabilities in {checked} installed formula{}.",
            if checked == 1 { "" } else { "e" }
        );
        return Ok(0);
    }
    let vuln_noun = if total == 1 {
        "vulnerability"
    } else {
        "vulnerabilities"
    };
    println!(
        "{total} {vuln_noun} in {} of {checked} installed formulae.",
        report.len()
    );
    Ok(1)
}
