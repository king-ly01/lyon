use crate::{Result, model::Model, platform, profiles, progress};
use std::{collections::BTreeMap, io::Read, path::Path};

const ROLES: [&str; 3] = ["explore", "core", "audit"];
const FILE: &str = "agent-routing.json";
const USAGE: &str = "用法：/agents model explore|core|audit PROFILE|off";
type Bindings = BTreeMap<String, String>;

pub(crate) fn classify(task: &str, writable: bool) -> &'static str {
    let text = task.to_ascii_lowercase();
    let matches = |en: &[&str], zh: &[&str]| {
        text.split(|c: char| !c.is_ascii_alphabetic())
            .any(|word| en.contains(&word))
            || zh.iter().any(|term| text.contains(term))
    };
    if matches(
        &[
            "audit",
            "review",
            "verify",
            "security",
            "regression",
            "vulnerabilities",
        ],
        &[
            "审计",
            "审查",
            "评审",
            "复核",
            "复审",
            "审核",
            "验证",
            "验收",
            "安全检查",
            "漏洞",
            "回归检查",
        ],
    ) {
        "audit"
    } else if !writable
        && matches(
            &["explore", "locate", "find", "search", "summarize"],
            &["探索", "查找", "搜索", "梳理", "定位", "只读"],
        )
    {
        "explore"
    } else if writable
        || matches(
            &[
                "implement",
                "refactor",
                "rewrite",
                "modify",
                "migrate",
                "redesign",
                "fix",
                "debug",
                "architecture",
                "complex",
            ],
            &[
                "实现", "重构", "重写", "迁移", "修复", "修改", "架构", "复杂", "调试",
            ],
        )
    {
        "core"
    } else {
        "explore"
    }
}

fn valid_binding(name: &str) -> bool {
    name != "off" && profiles::valid_name(name) && !progress::credential_bearing(name, None)
}

fn read(path: &Path) -> Result<Bindings> {
    let Some(file) = platform::open_config(path)? else {
        return Ok(Bindings::new());
    };
    let mut bytes = Vec::new();
    file.take(4097).read_to_end(&mut bytes)?;
    let invalid = "子任务模型路由配置无效";
    if bytes.len() > 4096 {
        return Err(invalid.into());
    }
    let bindings: Bindings = serde_json::from_slice(&bytes).map_err(|_| invalid)?;
    if bindings
        .iter()
        .any(|(role, name)| !ROLES.contains(&role.as_str()) || !valid_binding(name))
    {
        return Err(invalid.into());
    }
    Ok(bindings)
}

pub fn command(arg: &str) -> Result<String> {
    command_at(&platform::config_root()?.join(FILE), arg, profiles::resolve)
}

pub fn summary() -> Result<String> {
    let bindings = read(&platform::config_root()?.join(FILE))?;
    Ok(ROLES
        .iter()
        .map(|role| {
            format!(
                "{role}: {}",
                bindings.get(*role).map(String::as_str).unwrap_or("off")
            )
        })
        .collect::<Vec<_>>()
        .join(" · "))
}

fn command_at(
    path: &Path,
    arg: &str,
    resolve: impl FnOnce(&str) -> Result<Model>,
) -> Result<String> {
    let args = arg.split_whitespace().collect::<Vec<_>>();
    let bindings = match args.as_slice() {
        [] | ["status"] => read(path)?,
        [role, name] if ROLES.contains(role) => {
            if *name != "off" {
                if !valid_binding(name) {
                    return Err(USAGE.into());
                }
                let model = resolve(name).map_err(|_| "指定的 profile 不存在或凭据不可用")?;
                if progress::credential_bearing(name, model.key.as_deref()) {
                    return Err(USAGE.into());
                }
            }
            let _lock = platform::config_lock(path)?;
            let mut bindings = read(path)?;
            if *name == "off" {
                bindings.remove(*role);
            } else {
                bindings.insert(role.to_string(), name.to_string());
            }
            platform::atomic_config(path, &serde_json::to_vec_pretty(&bindings)?)?;
            bindings
        }
        _ => return Err(USAGE.into()),
    };
    let mut status = String::from("子任务模型路由");
    for role in ROLES {
        let name = bindings
            .get(role)
            .map(String::as_str)
            .unwrap_or("off（继承父模型）");
        status.push_str(&format!("\n{role}: {name}"));
    }
    Ok(format!("{status}\n{USAGE}"))
}

pub fn route(parent: &Model, task: &str, writable: bool) -> Result<Model> {
    let bindings = read(&platform::config_root()?.join(FILE))?;
    select(
        parent,
        &bindings,
        classify(task, writable),
        profiles::resolve,
    )
}

pub fn for_role(parent: &Model, role: &str) -> Result<Model> {
    let role = match role {
        "audit" | "reviewer" | "tester" => "audit",
        "core" | "coder" | "writer" => "core",
        _ => "explore",
    };
    select(
        parent,
        &read(&platform::config_root()?.join(FILE))?,
        role,
        profiles::resolve,
    )
}

fn select(
    parent: &Model,
    bindings: &Bindings,
    role: &str,
    resolve: impl FnOnce(&str) -> Result<Model>,
) -> Result<Model> {
    let Some(name) = bindings.get(role) else {
        return Ok(parent.clone());
    };
    // Exact profile only: never search by model id or retry with a different account.
    let mut model = resolve(name).map_err(|_| {
        format!("{role} 已绑定的 profile 不可用，请检查凭据或执行 /agents model {role} off")
    })?;
    model.project.clone_from(&parent.project);
    model.plan = parent.plan;
    model.progress = parent.progress;
    Ok(model)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn model(key: &str) -> Result<Model> {
        Model::without_proxy("https://example.org/v1", Some(key.into()), "test")
    }

    #[test]
    fn bilingual_intent_and_precedence() {
        assert_eq!(classify("Review this refactor", true), "audit");
        assert_eq!(classify("审计本次修改", false), "audit");
        assert_eq!(classify("Plan a complex migration", false), "core");
        assert_eq!(classify("设计重构方案", false), "core");
        assert_eq!(classify("update docs", true), "core");
        assert_eq!(classify("Locate preview prefix", false), "explore");
        assert_eq!(classify("查找入口的实现，不修改文件", false), "explore");
    }

    #[test]
    fn only_explicit_profile_supplies_credentials() -> Result<()> {
        let mut parent = model("parent-key")?;
        parent.project = "project instructions".into();
        parent.plan = true;
        let bindings = Bindings::from([("audit".into(), "reviewer".into())]);
        let child = select(&parent, &bindings, "audit", |name| {
            assert_eq!(name, "reviewer");
            model("child-key")
        })?;
        assert_eq!(child.project, parent.project);
        assert!(child.plan);
        assert_eq!(child.key.as_deref(), Some("child-key"));
        let inherited = select(&parent, &bindings, "core", |_| panic!())?;
        assert_eq!(inherited.key.as_deref(), Some("parent-key"));
        let err = select(&parent, &bindings, "audit", |_| Err("secret".into()))
            .err()
            .unwrap();
        assert!(!err.to_string().contains("secret"));
        Ok(())
    }

    #[test]
    fn bindings_round_trip_without_secrets() -> Result<()> {
        let dir = std::env::temp_dir().join(format!("lyon-agent-routing-{}", std::process::id()));
        let path = dir.join(FILE);
        command_at(&path, "explore quick", |_| model("private-token"))?;
        command_at(&path, "audit careful", |_| model("private-token"))?;
        assert!(!std::fs::read_to_string(&path)?.contains("private-token"));
        let error = command_at(&path, "audit missing", |_| Err("secret".into())).unwrap_err();
        assert!(!error.to_string().contains("secret"));
        command_at(&path, "explore off", |_| panic!())?;
        let status = command_at(&path, "", |_| panic!())?;
        assert!(status.contains("explore: off") && status.contains("audit: careful"));
        platform::atomic_config(&path, br#"{"audit":"sk-123456789012345678901234567890"}"#)?;
        assert!(command_at(&path, "", |_| panic!()).is_err());
        std::fs::remove_dir_all(dir)?;
        Ok(())
    }
}
