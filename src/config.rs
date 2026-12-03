//! 環境変数から読む設定。

use std::path::PathBuf;

#[derive(Clone, Debug)]
pub struct Settings {
    /// DB（内蔵ディスク）
    pub data_dir: PathBuf,
    /// 原本（WAV・写真）と meta.json。録音専用の HDD に置く
    pub originals_dir: PathBuf,
    /// アップロード途中のファイル。原本と同じファイルシステムに置くと、受け取った後の移動が一瞬で済む
    pub uploads_dir: PathBuf,
    /// 公開する静的ファイル一式（HTML・JS・MP3・写真・JSON）
    pub public_dir: PathBuf,
    /// 公開ディレクトリをこのアプリから "/" で出す（サーバーでの公開と、手元の開発）
    pub serve_public: bool,
    /// Cloudflare Access の JWT を確かめる設定（管理画面の認証）
    pub access_team_domain: String,
    pub access_aud: String,
    /// 認証なしで管理画面を開く（手元の開発だけ）
    pub dev_no_auth: bool,
    /// 公開ディレクトリが変わった後に `sh -c` で実行するコマンド（例：別の場所への同期。今は使わない）
    pub publish_cmd: String,
    /// 1 ファイルの上限（バイト）
    pub max_upload_bytes: u64,
    pub listen: String,
}

fn flag(v: Option<String>) -> bool {
    matches!(
        v.as_deref().map(str::trim).map(str::to_ascii_lowercase).as_deref(),
        Some("1" | "true" | "yes" | "on")
    )
}

impl Settings {
    pub fn from_env() -> Self {
        Self::from_lookup(|k| std::env::var(k).ok())
    }

    pub fn from_lookup(get: impl Fn(&str) -> Option<String>) -> Self {
        let nonempty = |k: &str| get(k).map(|v| v.trim().to_string()).filter(|v| !v.is_empty());
        let data_dir = PathBuf::from(nonempty("FIELDREC_DATA_DIR").unwrap_or_else(|| "data".into()));
        let originals_dir = nonempty("FIELDREC_ORIGINALS_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| data_dir.join("originals"));
        let uploads_dir = nonempty("FIELDREC_UPLOADS_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| originals_dir.join("_uploads"));
        let public_dir =
            nonempty("FIELDREC_PUBLIC_DIR").map(PathBuf::from).unwrap_or_else(|| data_dir.join("public"));
        let max_gb: f64 = nonempty("FIELDREC_MAX_UPLOAD_GB").and_then(|v| v.parse().ok()).unwrap_or(8.0);
        Settings {
            data_dir,
            originals_dir,
            uploads_dir,
            public_dir,
            serve_public: flag(get("FIELDREC_SERVE_PUBLIC")),
            access_team_domain: nonempty("FIELDREC_ACCESS_TEAM_DOMAIN").unwrap_or_default(),
            access_aud: nonempty("FIELDREC_ACCESS_AUD").unwrap_or_default(),
            dev_no_auth: flag(get("FIELDREC_DEV_NO_AUTH")),
            publish_cmd: nonempty("FIELDREC_PUBLISH_CMD").unwrap_or_default(),
            max_upload_bytes: (max_gb * 1024.0 * 1024.0 * 1024.0) as u64,
            listen: nonempty("FIELDREC_LISTEN").unwrap_or_else(|| "127.0.0.1:8080".into()),
        }
    }

    pub fn db_path(&self) -> PathBuf {
        self.data_dir.join("fieldrec.sqlite3")
    }

    pub fn ensure_dirs(&self) -> std::io::Result<()> {
        for d in [&self.data_dir, &self.originals_dir, &self.uploads_dir, &self.public_dir] {
            std::fs::create_dir_all(d)?;
        }
        Ok(())
    }
}
