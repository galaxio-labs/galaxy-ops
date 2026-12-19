use orion_vars::vars::VarCollection;

pub mod compose;
mod conf;
pub mod diagnose;
pub mod init;
pub mod lock;
pub mod mod_list;
pub mod operator;
pub mod pack;
mod path;
pub mod perms;
mod prelude;
pub mod refs;
pub mod sec;
pub mod setting;
pub mod spec;
pub use crate::system::conf::{
    ExposeConf, ExposeRule, PermsConf, SecFileFormat, SecretsConf, Subscriber, SysConf, SysKind,
};
pub use crate::system::path::{SysOperatorPath, SysValuePaths};

/// 合并解析变量（`sys resolve` / `sys package`）时保留 `immutable:` 与 `system:` 两段。
///
/// `VarCollection::merge_system` 会清空 `immutable_vars`（与 `module_vars`）：
/// 变量定义能通过加载，写 `merged_vars.yml` 时却静默消失。这里按段合并：
/// - `system:`：后者覆盖前者（保持原语义）；
/// - `immutable:`：先出现者生效（不可变，不允许被后出现者改写）；
/// - `module:`：不进入解析基线（它只服务 `sys/setting` 的本地化）。
pub(crate) fn merge_resolved_vars(base: VarCollection, other: VarCollection) -> VarCollection {
    let merged = base.merge(other);
    let mut defs = Vec::new();
    for var in merged.immutable_vars() {
        defs.push(var.clone().with_mut_immutable());
    }
    for var in merged.system_vars() {
        defs.push(var.clone().with_mut_system());
    }
    VarCollection::define(defs)
}

#[cfg(test)]
mod tests {
    use super::*;
    use orion_vars::vars::VarDefinition;

    #[test]
    fn merge_resolved_vars_keeps_immutable_and_system_drops_module() {
        let base = VarCollection::define(vec![
            VarDefinition::from(("MOD_IMM", "base")).with_mut_immutable(),
            VarDefinition::from(("SHARED", "base")).with_mut_system(),
            VarDefinition::from(("ONLY_MOD", "base")).with_mut_module(),
        ]);
        let other = VarCollection::define(vec![
            VarDefinition::from(("MOD_IMM", "other")).with_mut_immutable(),
            VarDefinition::from(("SHARED", "other")).with_mut_system(),
            VarDefinition::from(("SETTING_IMM", "v")).with_mut_immutable(),
        ]);
        let merged = merge_resolved_vars(base, other);

        let imm: Vec<_> = merged
            .immutable_vars()
            .iter()
            .map(|v| v.name().as_str())
            .collect();
        assert_eq!(imm, vec!["MOD_IMM", "SETTING_IMM"]);
        // immutable 先出现者生效，不被后出现者改写
        assert_eq!(merged.immutable_vars()[0].value().to_string(), "base");
        // system 后者覆盖前者
        assert_eq!(merged.system_vars().len(), 1);
        assert_eq!(merged.system_vars()[0].name(), "SHARED");
        assert_eq!(merged.system_vars()[0].value().to_string(), "other");
        // module 段不进入解析基线
        assert!(merged.module_vars().is_empty());
    }
}
