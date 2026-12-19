//! 端到端（issue #30）：`immutable:` 变量端到端保留；站点 values 不得覆盖栈托管变量。

#![cfg(unix)]

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use tempfile::TempDir;

fn gops_bin() -> &'static str {
    env!("CARGO_BIN_EXE_gops")
}

fn run_gops(home: &Path, cwd: &Path, args: &[&str]) -> Output {
    Command::new(gops_bin())
        .current_dir(cwd)
        .env("HOME", home)
        .args(args)
        .output()
        .expect("gops should run")
}

fn stdout(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).to_string()
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).to_string()
}

fn setup() -> (TempDir, TempDir, PathBuf) {
    let home = tempfile::tempdir().unwrap();
    let root = tempfile::tempdir().unwrap();
    let out = run_gops(
        home.path(),
        root.path(),
        &["sys", "new", "--name", "demo", "--kind", "docker-compose"],
    );
    assert!(out.status.success(), "sys new failed: {}", stderr(&out));
    let sys = root.path().join("demo");
    (home, root, sys)
}

fn write_vars(sys: &Path, extra: &str) {
    std::fs::write(
        sys.join("sys/setting/vars.yml"),
        format!(
            "immutable:\n- name: GATEWAY_TAG\n  value: v0.86.0-alpha\n\
             system:\n- name: SERVICE_IMAGE\n  value: nginx:alpine\n\
             - name: SERVICE_PORT\n  value: 8080\n{extra}"
        ),
    )
    .unwrap();
}

/// 复现 1：`immutable:` 不再在 `sys resolve` 后丢失，并进入 localize 基线（`.env`）。
#[test]
fn resolve_and_localize_keep_immutable_vars() {
    let (home, _root, sys) = setup();
    write_vars(&sys, "");

    let out = run_gops(home.path(), &sys, &["sys", "resolve"]);
    assert!(out.status.success(), "resolve failed: {}", stderr(&out));
    let merged = std::fs::read_to_string(sys.join("sys/merged_vars.yml")).unwrap();
    assert!(merged.contains("immutable:"), "merged={merged}");
    assert!(merged.contains("GATEWAY_TAG"), "merged={merged}");

    let out = run_gops(
        home.path(),
        &sys,
        &["sys", "localize", "--only", "--no-flow", "--no-perms-check"],
    );
    assert!(out.status.success(), "localize failed: {}", stderr(&out));
    let env = std::fs::read_to_string(sys.join(".env")).unwrap();
    assert!(env.contains("GATEWAY_TAG=v0.86.0-alpha"), ".env={env}");
    assert!(env.contains("SERVICE_IMAGE=nginx:alpine"), ".env={env}");

    // `sys diff --json` 的 MUTABILITY 现在是可信的（immutable / system）
    let out = run_gops(home.path(), &sys, &["sys", "diff", "--json", "--all"]);
    assert!(out.status.success(), "diff failed: {}", stderr(&out));
    let diff = stdout(&out);
    let parsed: serde_json::Value = serde_json::from_str(&diff).unwrap();
    let rows = parsed["system"].as_array().unwrap();
    let tag = rows
        .iter()
        .find(|r| r["key"] == "GATEWAY_TAG")
        .expect("GATEWAY_TAG row");
    assert_eq!(tag["mutability"], "immutable", "diff={diff}");
    let image = rows
        .iter()
        .find(|r| r["key"] == "SERVICE_IMAGE")
        .expect("SERVICE_IMAGE row");
    assert_eq!(image["mutability"], "system", "diff={diff}");
}

/// 复现 2a：站点 `values/sys_value.yml` 覆盖 `immutable:` 变量 → localize 阻断（非零退出）。
#[test]
fn localize_blocks_site_override_of_immutable_var() {
    let (home, _root, sys) = setup();
    write_vars(&sys, "");

    let out = run_gops(
        home.path(),
        &sys,
        &["sys", "localize", "--no-flow", "--no-perms-check"],
    );
    assert!(out.status.success(), "localize failed: {}", stderr(&out));
    assert!(
        std::fs::read_to_string(sys.join(".env"))
            .unwrap()
            .contains("GATEWAY_TAG=v0.86.0-alpha")
    );

    std::fs::write(
        sys.join("values/sys_value.yml"),
        "GATEWAY_TAG: v0.76.0-alpha\n",
    )
    .unwrap();

    let out = run_gops(
        home.path(),
        &sys,
        &["sys", "localize", "--no-flow", "--no-perms-check"],
    );
    assert!(
        !out.status.success(),
        "localize must fail on immutable override; stdout={} stderr={}",
        stdout(&out),
        stderr(&out)
    );
    let combined = format!("{}{}", stdout(&out), stderr(&out));
    assert!(
        combined.contains("GATEWAY_TAG") && combined.contains("immutable"),
        "error should name the variable and mutability; output={combined}"
    );
    // 旧 `.env` 不被这次失败的 localize 覆盖
    let env = std::fs::read_to_string(sys.join(".env")).unwrap();
    assert!(
        env.contains("GATEWAY_TAG=v0.86.0-alpha") && !env.contains("v0.76.0-alpha"),
        ".env={env}"
    );

    // 删掉覆盖项后恢复成功
    std::fs::write(sys.join("values/sys_value.yml"), "# empty\n").unwrap();
    let out = run_gops(
        home.path(),
        &sys,
        &["sys", "localize", "--no-flow", "--no-perms-check"],
    );
    assert!(out.status.success(), "localize failed: {}", stderr(&out));
}

/// `--only` 路径与 `values/value.yml`（customer 层）同样会阻断不可覆盖变量。
#[test]
fn localize_only_and_customer_layer_block_immutable_override() {
    let (home, _root, sys) = setup();
    write_vars(&sys, "");

    let out = run_gops(
        home.path(),
        &sys,
        &["sys", "localize", "--no-flow", "--no-perms-check"],
    );
    assert!(out.status.success(), "localize failed: {}", stderr(&out));

    // customer 层（values/value.yml）覆盖 immutable → 阻断，并指出来源文件
    std::fs::write(sys.join("values/value.yml"), "GATEWAY_TAG: v0.75.0-alpha\n").unwrap();
    let out = run_gops(
        home.path(),
        &sys,
        &["sys", "localize", "--only", "--no-flow", "--no-perms-check"],
    );
    assert!(!out.status.success(), "localize --only must fail");
    let combined = format!("{}{}", stdout(&out), stderr(&out));
    assert!(
        combined.contains("GATEWAY_TAG") && combined.contains("value.yml"),
        "output={combined}"
    );

    // sys_value 层覆盖在 `--only` 下同样阻断
    std::fs::write(sys.join("values/value.yml"), "# empty\n").unwrap();
    std::fs::write(
        sys.join("values/sys_value.yml"),
        "GATEWAY_TAG: v0.76.0-alpha\n",
    )
    .unwrap();
    let out = run_gops(
        home.path(),
        &sys,
        &["sys", "localize", "--only", "--no-flow", "--no-perms-check"],
    );
    assert!(!out.status.success(), "localize --only must fail");
    let combined = format!("{}{}", stdout(&out), stderr(&out));
    assert!(
        combined.contains("GATEWAY_TAG") && combined.contains("sys_value.yml"),
        "output={combined}"
    );

    // 两个覆盖层都清空后 `--only` 恢复成功
    std::fs::write(sys.join("values/sys_value.yml"), "# empty\n").unwrap();
    let out = run_gops(
        home.path(),
        &sys,
        &["sys", "localize", "--only", "--no-flow", "--no-perms-check"],
    );
    assert!(out.status.success(), "localize failed: {}", stderr(&out));
}

/// 复现 2b：`sys-prj.yml: locked_values` 可锁定 `system:` 段里由栈托管的变量。
#[test]
fn localize_blocks_site_override_of_locked_system_var() {
    let (home, _root, sys) = setup();
    std::fs::write(
        sys.join("sys/setting/vars.yml"),
        "system:\n- name: GATEWAY_TAG\n  value: v0.86.0-alpha\n\
         - name: SERVICE_IMAGE\n  value: nginx:alpine\n",
    )
    .unwrap();
    let conf_path = sys.join("sys-prj.yml");
    let mut conf = std::fs::read_to_string(&conf_path).unwrap();
    if !conf.ends_with('\n') {
        conf.push('\n');
    }
    conf.push_str("locked_values:\n- GATEWAY_TAG\n");
    std::fs::write(&conf_path, conf).unwrap();

    let out = run_gops(
        home.path(),
        &sys,
        &["sys", "localize", "--no-flow", "--no-perms-check"],
    );
    assert!(out.status.success(), "localize failed: {}", stderr(&out));
    assert!(
        std::fs::read_to_string(sys.join(".env"))
            .unwrap()
            .contains("GATEWAY_TAG=v0.86.0-alpha")
    );

    std::fs::write(
        sys.join("values/sys_value.yml"),
        "GATEWAY_TAG: v0.76.0-alpha\n",
    )
    .unwrap();
    let out = run_gops(
        home.path(),
        &sys,
        &["sys", "localize", "--no-flow", "--no-perms-check"],
    );
    assert!(
        !out.status.success(),
        "localize must fail on locked override; stdout={} stderr={}",
        stdout(&out),
        stderr(&out)
    );
    let combined = format!("{}{}", stdout(&out), stderr(&out));
    assert!(
        combined.contains("GATEWAY_TAG"),
        "error should name the variable; output={combined}"
    );
    // 未被锁定的 system 变量仍可被站点覆盖
    std::fs::write(
        sys.join("values/sys_value.yml"),
        "SERVICE_IMAGE: custom:1\n",
    )
    .unwrap();
    let out = run_gops(
        home.path(),
        &sys,
        &["sys", "localize", "--no-flow", "--no-perms-check"],
    );
    assert!(out.status.success(), "localize failed: {}", stderr(&out));
    assert!(
        std::fs::read_to_string(sys.join(".env"))
            .unwrap()
            .contains("SERVICE_IMAGE=custom:1")
    );
}
