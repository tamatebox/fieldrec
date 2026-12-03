use fieldrec::config::Settings;

// 待ち受けは 1 スレッドで足りる。重い処理はブロッキング用のスレッドと処理のスレッドで動かす
#[tokio::main(flavor = "current_thread")]
async fn main() {
    let settings = Settings::from_env();
    if !settings.dev_no_auth && (settings.access_team_domain.is_empty() || settings.access_aud.is_empty()) {
        eprintln!(
            "注意：FIELDREC_ACCESS_TEAM_DOMAIN と FIELDREC_ACCESS_AUD が無いので、管理画面は 503 を返す"
        );
    }
    let listen = settings.listen.clone();
    let (app, _worker) = fieldrec::build(settings, None).unwrap_or_else(|e| {
        eprintln!("起動できません: {e}");
        std::process::exit(1);
    });
    let listener = tokio::net::TcpListener::bind(&listen).await.unwrap_or_else(|e| {
        eprintln!("{listen} で待ち受けられません: {e}");
        std::process::exit(1);
    });
    eprintln!("fieldrec: {listen} で待ち受ける");
    if let Err(e) = axum::serve(listener, app).with_graceful_shutdown(shutdown()).await {
        eprintln!("止まりました: {e}");
        std::process::exit(1);
    }
}

async fn shutdown() {
    let ctrl_c = tokio::signal::ctrl_c();
    #[cfg(unix)]
    {
        let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            .expect("SIGTERM を受けられません");
        tokio::select! {
            _ = ctrl_c => {}
            _ = term.recv() => {}
        }
    }
    #[cfg(not(unix))]
    let _ = ctrl_c.await;
}
