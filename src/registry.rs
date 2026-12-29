//! 应用注册表：集中构建默认应用规格与策略，配置覆盖路径与端口。
//! 新增应用只需在策略模块提供 spec + strategy，并在此登记一行。

use crate::config::{apply_overrides, Config};
use crate::model::AppSpec;
use crate::strategy::{qoder, trae_cn, workbuddy, CheckinStrategy};

pub struct AppEntry {
    pub spec: AppSpec,
    pub strategy: Box<dyn CheckinStrategy>,
}

pub fn default_entries() -> Vec<AppEntry> {
    vec![
        AppEntry {
            spec: workbuddy::workbuddy_spec(),
            strategy: workbuddy::strategy(),
        },
        AppEntry {
            spec: workbuddy::workbuddy_intl_spec(),
            strategy: workbuddy::strategy(),
        },
        AppEntry {
            spec: trae_cn::spec(),
            strategy: trae_cn::strategy(),
        },
        AppEntry {
            spec: qoder::qoder_cn_spec(),
            strategy: qoder::strategy(),
        },
        AppEntry {
            spec: qoder::qoder_intl_spec(),
            strategy: qoder::strategy(),
        },
    ]
}

pub fn build_entries(config: &Config) -> Vec<AppEntry> {
    let mut entries = default_entries();
    let mut specs: Vec<AppSpec> = entries.iter().map(|e| e.spec.clone()).collect();
    apply_overrides(&mut specs, config);
    for (entry, spec) in entries.iter_mut().zip(specs.into_iter()) {
        entry.spec = spec;
    }
    entries
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_registry_keeps_legacy_order_and_keys() {
        let entries = default_entries();
        let keys: Vec<&str> = entries.iter().map(|e| e.spec.key.as_str()).collect();
        assert_eq!(
            keys,
            vec!["workbuddy", "workbuddy_intl", "trae_cn", "qoder_cn", "qoder_intl"]
        );
        let ports: Vec<u16> = entries.iter().map(|e| e.spec.port).collect();
        assert_eq!(ports, vec![19222, 19226, 19223, 19224, 19225]);
    }

    #[test]
    fn config_overrides_app_paths_and_port() {
        let cfg = crate::config::parse(
            r#"{"apps":{"workbuddy":{"port":20000,"app_path":"/tmp/WB.app"}}}"#,
        )
        .unwrap();
        let entries = build_entries(&cfg);
        let wb = entries.iter().find(|e| e.spec.key == "workbuddy").unwrap();
        assert_eq!(wb.spec.port, 20000);
        assert_eq!(wb.spec.app_path, "/tmp/WB.app");
        let intl = entries.iter().find(|e| e.spec.key == "workbuddy_intl").unwrap();
        assert_eq!(intl.spec.port, 19226);
    }
}
