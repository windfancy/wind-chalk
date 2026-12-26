//! CLI 维护子命令（M7）：`export` / `import` / `gc` 端到端。

use wc_store::{Db, SqliteStore, migrations};
use wind_chalk::cli::Common;
use wind_chalk::serve;

fn temp_common(dir: &std::path::Path) -> Common {
    Common {
        home: Some(dir.to_path_buf()),
        ..Common::default()
    }
}

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
}

fn seed_session(common: &Common, session_id: &str, message: &str) {
    let paths = serve::paths_for(common).unwrap();
    paths.ensure().unwrap();
    let db = Db::open(&paths.db_file).unwrap();
    db.run_sync(migrations::apply).unwrap();
    let store = SqliteStore::new(db);
    runtime()
        .block_on(async {
            store
                .create_session(session_id, Some("导出测试"), None)
                .await?;
            store
                .append_message(
                    session_id,
                    None,
                    "user",
                    &serde_json::json!({ "text": message }).to_string(),
                    None,
                    None,
                    None,
                )
                .await?;
            let item = wc_core::NewChannelMessage::new(
                session_id,
                wc_core::Channel::System,
                "notice",
                "run_manager",
                serde_json::json!({ "code": "test", "text": message }),
            );
            wc_channel::ChannelStore::append_batch(&store, vec![item])
                .await
                .map_err(|error| wc_store::StoreError::Sqlite(error.to_string()))?;
            Ok::<(), wc_store::StoreError>(())
        })
        .unwrap();
}

#[test]
fn export_import_and_gc_commands_round_trip() {
    // 源主目录：建会话 → export
    let source = tempfile::tempdir().unwrap();
    let source_common = temp_common(source.path());
    seed_session(&source_common, "s_cli", "你好，导出我");
    let zip_path = source.path().join("out.zip");
    let mut export_common = source_common.clone();
    export_common.session = Some("s_cli".into());
    export_common.out = Some(zip_path.clone());
    let message = serve::export_command(&export_common).unwrap();
    assert!(message.contains("export bytes="), "{message}");
    assert!(zip_path.is_file());
    let bytes = std::fs::read(&zip_path).unwrap();
    assert_eq!(&bytes[..2], b"PK", "应是 zip 归档");

    // 缺 --session 时给出明确错误
    let missing = serve::export_command(&Common {
        home: Some(source.path().to_path_buf()),
        ..Common::default()
    })
    .unwrap_err();
    assert!(missing.to_string().contains("--session"), "{missing}");

    // 目标主目录：import → 新会话带原消息与通道事件（原 id 在目标库空闲时沿用）
    let target = tempfile::tempdir().unwrap();
    let target_common = temp_common(target.path());
    let paths = serve::paths_for(&target_common).unwrap();
    paths.ensure().unwrap();
    let mut import_common = target_common.clone();
    import_common.file = Some(zip_path.clone());
    let message = serve::import_command(&import_common).unwrap();
    assert!(message.contains("已导入"), "{message}");
    assert!(message.contains("messages=1"), "{message}");
    assert!(message.contains("channel=1"), "{message}");

    let db = Db::open(&paths.db_file).unwrap();
    let store = SqliteStore::new(db);
    let sessions = runtime().block_on(store.list_sessions(10)).unwrap();
    let imported = sessions
        .iter()
        .find(|session| {
            session
                .title
                .as_deref()
                .is_some_and(|title| title.contains("导入"))
        })
        .expect("应导入出一个新会话");
    assert_eq!(imported.id, "s_cli", "原 id 在目标库空闲时沿用");
    let history = runtime().block_on(store.history("s_cli", 10)).unwrap();
    assert_eq!(history.len(), 1);
    assert!(history[0].content_json.contains("你好，导出我"));

    // 再导入一次：原 id 已占用 → 生成新 id，不覆盖已有会话
    let message = serve::import_command(&import_common).unwrap();
    assert!(message.contains("已导入"), "{message}");
    assert!(
        !message.contains("session=s_cli"),
        "第二次应换新 id: {message}"
    );
    assert_eq!(
        runtime().block_on(store.list_sessions(10)).unwrap().len(),
        2
    );

    // 坏 zip → 明确报错
    let bad_zip = target.path().join("bad.zip");
    std::fs::write(&bad_zip, b"not a zip").unwrap();
    let mut bad_common = target_common.clone();
    bad_common.file = Some(bad_zip);
    let error = serve::import_command(&bad_common).unwrap_err();
    assert!(error.to_string().contains("zip"), "{error}");

    // gc：孤儿文件被清掉，被证据引用的文件保留
    let evidence_dir = paths.evidence_dir.clone();
    std::fs::create_dir_all(&evidence_dir).unwrap();
    let orphan_name = "a".repeat(64);
    let orphan_path = evidence_dir.join(&orphan_name);
    std::fs::write(&orphan_path, b"orphan").unwrap();
    let old_time = std::time::SystemTime::now() - std::time::Duration::from_secs(2 * 3600);
    std::fs::File::options()
        .write(true)
        .open(&orphan_path)
        .unwrap()
        .set_times(std::fs::FileTimes::new().set_modified(old_time))
        .unwrap();
    let row = runtime()
        .block_on(store.write_evidence(
            &evidence_dir,
            wc_store::NewEvidence {
                node_key: None,
                session_id: "s_cli".into(),
                run_id: None,
                tool_call_id: None,
                kind: "tool_output".into(),
                bytes: b"kept-evidence".to_vec(),
                mime: None,
                meta_json: None,
            },
        ))
        .unwrap();
    let message = serve::gc_command(&target_common).unwrap();
    assert!(message.contains("gc evidence_rows="), "{message}");
    assert!(
        !orphan_path.exists(),
        "孤儿文件应被删除"
    );
    assert!(
        evidence_dir.join(&row.sha256).exists(),
        "被引用的证据文件不能删（保留期 24h 内）"
    );
}
