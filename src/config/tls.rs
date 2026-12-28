use std::path::PathBuf;

#[derive(Clone, Debug)]
pub struct AcmeConfig {
    pub email: String,
    pub names: Vec<String>,
    pub output_dir: PathBuf,
    pub allow_first_wildcard: bool,
    pub renewal_window_secs: u64,
    // Interval between runtime renewal attempts (the ACME call itself renews only
    // inside `renewal_window`).
    pub renew_check_interval_secs: u64,
    // Break-glass: serve despite a SAN/name mismatch at startup.
    pub allow_san_mismatch: bool,
    pub proxy: Option<String>,
    pub debug: bool,
    pub propagation_check_disabled: bool,
    pub propagation_check_strict: bool,
    pub provider: AcmeProvider,
}

#[derive(Clone, Debug)]
pub enum AcmeProvider {
    Ispone {
        base_url: String,
        authorization: String,
    },
    ExecPath {
        exec_path: PathBuf,
    },
}

