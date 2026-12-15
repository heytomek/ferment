//! `skill [--list] [--install DIR] [NAME]`: the agent skill that teaches a
//! coding agent to drive fm. It lives in `.agents/skills/<name>/SKILL.md`,
//! where `npx skills add racetozero/ferment` finds it; `skills/<name>.md` in
//! this crate is the copy that ships in the binary, and a test keeps them
//! equal.

use super::Ctx;
use crate::args::Args;
use anyhow::{Context as _, Result, bail};
use ferment_core::ui;

/// Every skill as (name, SKILL.md text).
pub const SKILLS: [(&str, &str); 1] = [("ferment", include_str!("../../skills/ferment.md"))];

fn description(text: &str) -> &str {
    text.lines()
        .find_map(|line| line.strip_prefix("description: "))
        .unwrap_or_default()
}

pub fn skill(_ctx: &mut Ctx, args: &mut Args) -> Result<u8> {
    let list = args.flag(&["--list"]);
    let install = args.value("--install");
    let named = args.named()?;
    if list {
        for (name, text) in SKILLS {
            ui::say(format_args!("{name:<10} {}", description(text)));
        }
        return Ok(0);
    }
    if let Some(dir) = install {
        for (name, text) in SKILLS {
            let file = std::path::Path::new(&dir).join(name).join("SKILL.md");
            std::fs::create_dir_all(file.parent().unwrap_or(&file)).with_context(|| {
                format!(
                    "create {}. Choose a writable folder for --install",
                    file.display()
                )
            })?;
            std::fs::write(&file, text).with_context(|| format!("write {}", file.display()))?;
            ui::say(format_args!("{}", file.display()));
        }
        return Ok(0);
    }
    let name = named.first().map_or("ferment", String::as_str);
    let Some((_, text)) = SKILLS.iter().find(|(skill, _)| *skill == name) else {
        let names: Vec<&str> = SKILLS.iter().map(|(name, _)| *name).collect();
        bail!(
            "There is no skill named `{name}`.\nUse one of: {}",
            names.join(", ")
        );
    };
    // Plain Markdown, so `fm skill > SKILL.md` works.
    ui::say(format_args!("{}", text.trim_end()));
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The embedded copies equal `.agents/skills/<name>/SKILL.md`.
    #[test]
    fn embedded_skills_match_agents_skills() {
        let root = concat!(env!("CARGO_MANIFEST_DIR"), "/../..");
        for (name, text) in SKILLS {
            let source = std::fs::read_to_string(format!("{root}/.agents/skills/{name}/SKILL.md"))
                .expect("SKILL.md");
            assert!(
                source == text,
                "crates/ferment/skills/{name}.md differs from .agents/skills/{name}/SKILL.md; copy it"
            );
            assert!(text.starts_with(&format!("---\nname: {name}\n")));
            assert!(!description(text).is_empty());
        }
    }
}
