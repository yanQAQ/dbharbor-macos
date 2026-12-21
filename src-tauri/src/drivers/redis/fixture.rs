//! 依赖真实 Docker 夹具（`dbharbor-redis` + 双跳 SSH + TLS）的 Redis 端到端集成测试。
//!
//! 遵循本项目的独立验证原则：写完后另开一条独立 Redis 连接核对真实落盘状态，
//! 并核对本地审计库 `harbor.db` 的持久化记录，不拿闸门返回值自证。

use std::sync::Arc;

use uuid::Uuid;

use crate::{
    drivers::{
        endpoint::{Secrets, ServerTarget, SslMode, SslSettings},
        fixture::DbFixture,
        redis::{policy::RedisMutation, RedisDriver, RedisValue},
        SessionLimits,
    },
    error::ErrorCode,
    safety::{
        audit::{Source, Status},
        service::{Acknowledgment, Confirmation, RedisConsoleOutcome},
        SafetyService,
    },
    sql::Level,
    vault::{
        ConnectionInput, ConnectionSecrets, ConnectionService, ConnectionTarget, MemorySecrets,
        SettingsService,
    },
};

fn redis_target(f: &DbFixture, port: u16, ssl: SslMode, db: &str) -> ServerTarget {
    let ca_file = (ssl == SslMode::CustomCa).then(|| f.ca_file.to_string_lossy().into_owned());
    ServerTarget {
        host: f.host.clone(),
        port,
        // 传统 requirepass 模式，用户名留空
        user: String::new(),
        database: db.to_string(),
        ssl: SslSettings { mode: ssl, ca_file },
        ssh: None,
    }
}

fn redis_secrets(f: &DbFixture) -> Secrets {
    Secrets {
        password: Some(f.password.clone()),
        ..Secrets::default()
    }
}

fn make_services(dir: &std::path::Path) -> (Arc<ConnectionService>, SafetyService) {
    let config_dir = dir.join("config");
    let settings = Arc::new(SettingsService::new(config_dir.clone()));
    let connections = Arc::new(ConnectionService::new(
        config_dir,
        Box::new(MemorySecrets::new()),
        Arc::clone(&settings),
    ));
    let safety = SafetyService::new(Arc::clone(&connections), settings, dir);
    (connections, safety)
}

fn save_redis_conn(
    connections: &ConnectionService,
    name: &str,
    target: ServerTarget,
    password: &str,
    read_only: bool,
) -> String {
    let saved = connections
        .save(
            ConnectionInput {
                id: None,
                name: name.to_string(),
                color: Some("red".to_string()),
                favorite: false,
                read_only,
                target: ConnectionTarget::Redis(target),
            },
            Some(ConnectionSecrets {
                password: Some(Some(password.to_string())),
                ..ConnectionSecrets::default()
            }),
        )
        .unwrap();
    saved.id
}

#[tokio::test]
async fn auth_tls_modes_and_double_jump_ssh_tunnel_work_against_real_redis() {
    let Some((f, tls_port)) = DbFixture::redis() else {
        return;
    };
    let limits = SessionLimits::default();

    // 1. 错误密码与无密码必须认证失败，且报错不泄露密码
    let plain = redis_target(&f, f.port, SslMode::Disabled, "0");
    let bad_pw = "wrong-secret-xyz";
    let err = RedisDriver::connect_with_limits(
        &plain,
        &Secrets {
            password: Some(bad_pw.to_string()),
            ..Secrets::default()
        },
        false,
        limits,
    )
    .await
    .err()
    .expect("错误密码必须被拒");
    assert_eq!(err.code, ErrorCode::Connection, "{err:?}");
    assert!(!err.message.contains(bad_pw), "报错不能泄露密码");

    let no_pw_err = RedisDriver::connect_with_limits(&plain, &Secrets::default(), false, limits)
        .await
        .err()
        .expect("无密码连带 requirepass 的实例必须被拒");
    assert_eq!(no_pw_err.code, ErrorCode::Connection, "{no_pw_err:?}");

    // 2. 明文端口：Disabled / Preferred（自动回退明文）成功；Required 必须失败绝不降级
    let d_plain = RedisDriver::connect_with_limits(&plain, &redis_secrets(&f), false, limits)
        .await
        .unwrap();
    assert!(
        d_plain.engine_label().starts_with("Redis 7"),
        "{}",
        d_plain.engine_label()
    );

    let pref_plain = redis_target(&f, f.port, SslMode::Preferred, "0");
    let _ = RedisDriver::connect_with_limits(&pref_plain, &redis_secrets(&f), false, limits)
        .await
        .expect("Preferred 连明文端口应回退明文成功");

    let req_plain = redis_target(&f, f.port, SslMode::Required, "0");
    let err = RedisDriver::connect_with_limits(&req_plain, &redis_secrets(&f), false, limits)
        .await
        .err()
        .expect("Required 连明文端口绝不能降级");
    assert_eq!(err.code, ErrorCode::Tls, "{err:?}");

    // 3. TLS 端口：CustomCa / Preferred 成功；WrongCa / Required（自签 CA 不在公共根证书里）必须失败
    let custom_tls = redis_target(&f, tls_port, SslMode::CustomCa, "0");
    let d_tls = RedisDriver::connect_with_limits(&custom_tls, &redis_secrets(&f), false, limits)
        .await
        .expect("CustomCa 连 TLS 端口应成功");
    let pong = d_tls.exec_readonly(&[b"PING".to_vec()]).await.unwrap();
    assert_eq!(pong.output, "PONG");

    let pref_tls = redis_target(&f, tls_port, SslMode::Preferred, "0");
    let _ = RedisDriver::connect_with_limits(&pref_tls, &redis_secrets(&f), false, limits)
        .await
        .expect("Preferred 连 TLS 端口应加密成功");

    let mut wrong_ca = redis_target(&f, tls_port, SslMode::CustomCa, "0");
    wrong_ca.ssl.ca_file = Some(f.wrong_ca_file.to_string_lossy().into_owned());
    let err = RedisDriver::connect_with_limits(&wrong_ca, &redis_secrets(&f), false, limits)
        .await
        .err()
        .expect("错误 CA 必须被拒");
    assert_eq!(err.code, ErrorCode::Tls, "{err:?}");

    let req_tls = redis_target(&f, tls_port, SslMode::Required, "0");
    let err = RedisDriver::connect_with_limits(&req_tls, &redis_secrets(&f), false, limits)
        .await
        .err()
        .expect("Required 拒绝自签名 CA");
    assert_eq!(err.code, ErrorCode::Tls, "{err:?}");

    // 4. 双跳 SSH 隧道 + CustomCa TLS（验证 SNI 与证书 SAN 使用容器名 dbharbor-redis 而非 127.0.0.1）
    if f.ssh.is_some() {
        let mut tun_target = f.tunnel_target(f.key_auth(), true);
        tun_target.port = 6380; // 容器内部 TLS 端口
        tun_target.user = String::new();
        tun_target.database = "0".to_string();
        let tun_secrets = f.tunnel_secrets();
        let d_tun = RedisDriver::connect_with_limits(&tun_target, &tun_secrets, false, limits)
            .await
            .expect("双跳 SSH + CustomCa TLS 连接内部 Redis 应成功");
        let reply = d_tun
            .exec_readonly(&[b"ECHO".to_vec(), b"via-ssh-tls".to_vec()])
            .await
            .unwrap();
        assert_eq!(reply.output, "via-ssh-tls");
    }
}

#[tokio::test]
async fn all_data_types_scan_ttl_readonly_and_safety_gate_end_to_end() {
    let Some((f, _tls_port)) = DbFixture::redis() else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let (connections, safety) = make_services(dir.path());
    let prefix = format!("t:{}:", Uuid::new_v4().simple());

    // 在 db4 上操作，避免影响 db0
    let rw_id = save_redis_conn(
        &connections,
        "测试 Redis",
        redis_target(&f, f.port, SslMode::Disabled, "4"),
        &f.password,
        false,
    );
    let ro_id = save_redis_conn(
        &connections,
        "只读 Redis",
        redis_target(&f, f.port, SslMode::Disabled, "4"),
        &f.password,
        true,
    );
    let status = connections.connect(&rw_id).await.unwrap();
    assert!(status.engine.starts_with("Redis"));
    assert!(!status.read_only);
    connections.connect(&ro_id).await.unwrap();

    // 独立验证连接（不经过被测会话）
    let verifier = RedisDriver::connect_with_limits(
        &redis_target(&f, f.port, SslMode::Disabled, "4"),
        &redis_secrets(&f),
        false,
        SessionLimits::default(),
    )
    .await
    .unwrap();

    // 1. 构造 6 种数据类型的键（全部经安全闸门提议 + 确认！）
    let k_str = format!("{prefix}str");
    let k_hash = format!("{prefix}hash");
    let k_list = format!("{prefix}list");
    let k_set = format!("{prefix}set");
    let k_zset = format!("{prefix}zset");
    let k_stream = format!("{prefix}stream");
    let k_renamed = format!("{prefix}renamed");

    // String + TTL
    let p = safety
        .propose_redis_mutation(
            &rw_id,
            &RedisMutation::SetString {
                key: k_str.clone(),
                value: r#"{"ok":true}"#.to_string(),
                ttl_secs: Some(300),
                keep_ttl: false,
            },
        )
        .await
        .unwrap();
    assert_eq!(p.level, Level::L1);
    assert_eq!(p.source, Source::Redis);
    assert_eq!(p.confirmation, Confirmation::None);
    let rep = safety
        .confirm(&p.id, &Acknowledgment::default())
        .await
        .unwrap();
    assert_eq!(rep.output.as_deref(), Some("OK"));

    // 独立验证落盘与 TTL
    let detail = verifier.inspect_key(&k_str, None).await.unwrap();
    assert_eq!(detail.key_type, "string");
    assert!(detail.ttl_secs > 200 && detail.ttl_secs <= 300);
    assert!(matches!(
        detail.value,
        RedisValue::String { ref text, binary: false, truncated: false, .. } if text == r#"{"ok":true}"#
    ));

    // PERSIST 清除 TTL
    let p = safety
        .propose_redis_mutation(
            &rw_id,
            &RedisMutation::SetTtl {
                key: k_str.clone(),
                ttl_secs: None,
            },
        )
        .await
        .unwrap();
    safety
        .confirm(&p.id, &Acknowledgment::default())
        .await
        .unwrap();
    assert_eq!(
        verifier.inspect_key(&k_str, None).await.unwrap().ttl_secs,
        -1
    );

    // Hash / List / Set / ZSet 结构化写
    for mutation in [
        RedisMutation::HashSet {
            key: k_hash.clone(),
            field: "role".into(),
            value: "admin".into(),
        },
        RedisMutation::HashSet {
            key: k_hash.clone(),
            field: "dept".into(),
            value: "eng".into(),
        },
        RedisMutation::ListPush {
            key: k_list.clone(),
            value: "first".into(),
            head: false,
        },
        RedisMutation::ListPush {
            key: k_list.clone(),
            value: "second".into(),
            head: false,
        },
        RedisMutation::ListSet {
            key: k_list.clone(),
            index: 1,
            value: "second-edited".into(),
        },
        RedisMutation::SetAdd {
            key: k_set.clone(),
            member: "alpha".into(),
        },
        RedisMutation::SetAdd {
            key: k_set.clone(),
            member: "beta".into(),
        },
        RedisMutation::ZSetAdd {
            key: k_zset.clone(),
            member: "alice".into(),
            score: 99.5,
        },
        RedisMutation::ZSetAdd {
            key: k_zset.clone(),
            member: "bob".into(),
            score: 42.0,
        },
    ] {
        let p = safety
            .propose_redis_mutation(&rw_id, &mutation)
            .await
            .unwrap();
        safety
            .confirm(&p.id, &Acknowledgment::default())
            .await
            .unwrap();
    }

    // Stream 经控制台 XADD 走安全闸门写入
    let out = safety
        .run_redis_console(&rw_id, &format!("XADD {k_stream} * event login user alice"))
        .await
        .unwrap();
    let RedisConsoleOutcome::Proposed { proposal } = out else {
        panic!("XADD 必须走提议");
    };
    safety
        .confirm(&proposal.id, &Acknowledgment::default())
        .await
        .unwrap();

    // 校验 6 种类型详情读取
    let h = verifier.inspect_key(&k_hash, None).await.unwrap();
    assert!(matches!(h.value, RedisValue::Hash { total: 2, .. }));
    let l = verifier.inspect_key(&k_list, None).await.unwrap();
    match l.value {
        RedisValue::List {
            total: 2, items, ..
        } => {
            assert_eq!(items[0].value, "first");
            assert_eq!(items[1].value, "second-edited");
        }
        other => panic!("{other:?}"),
    }
    let s = verifier.inspect_key(&k_set, None).await.unwrap();
    assert!(matches!(s.value, RedisValue::Set { total: 2, .. }));
    let z = verifier.inspect_key(&k_zset, None).await.unwrap();
    match z.value {
        RedisValue::ZSet {
            total: 2, entries, ..
        } => {
            assert_eq!(entries[0].member, "bob");
            assert_eq!(entries[1].member, "alice");
            assert_eq!(entries[1].score, "99.5");
        }
        other => panic!("{other:?}"),
    }
    let st = verifier.inspect_key(&k_stream, None).await.unwrap();
    assert!(matches!(st.value, RedisValue::Stream { total: 1, .. }));

    // 2. SCAN 模式匹配 + 类型筛选
    let rw_sess = connections.redis_session(&rw_id).unwrap();
    let scanned_all = rw_sess
        .scan_keys(None, Some(&format!("{prefix}*")), Some(100), None)
        .await
        .unwrap();
    assert_eq!(scanned_all.keys.len(), 6);
    let scanned_zset = rw_sess
        .scan_keys(None, Some(&format!("{prefix}*")), Some(100), Some("zset"))
        .await
        .unwrap();
    assert_eq!(scanned_zset.keys.len(), 1);
    assert_eq!(scanned_zset.keys[0].key, k_zset);

    // 3. 只读连接安全防线：只读命令全通，所有写提议与驱动写全被硬拦截
    let ro_out = safety
        .run_redis_console(&ro_id, &format!("GET {k_str}"))
        .await
        .unwrap();
    assert!(matches!(
        ro_out,
        RedisConsoleOutcome::Read { ref result } if result.output == r#"{"ok":true}"#
    ));
    let ro_mut_err = safety
        .propose_redis_mutation(
            &ro_id,
            &RedisMutation::SetString {
                key: k_str.clone(),
                value: "hacked".into(),
                ttl_secs: None,
                keep_ttl: false,
            },
        )
        .await
        .unwrap_err();
    assert_eq!(ro_mut_err.code, ErrorCode::Blocked);

    let ro_cmd_err = safety
        .run_redis_console(&ro_id, &format!("SET {k_str} hacked"))
        .await
        .unwrap_err();
    assert_eq!(ro_cmd_err.code, ErrorCode::Blocked);

    // 驱动层直接调用也必须拒绝
    let ro_sess = connections.redis_session(&ro_id).unwrap();
    let driver_ro_err = ro_sess
        .exec_guarded_write(4, &[b"DEL".to_vec(), k_str.as_bytes().to_vec()])
        .await
        .unwrap_err();
    assert_eq!(driver_ro_err.code, ErrorCode::Blocked);

    // 4. 控制台危险命令黑名单在可写连接同样拦截
    for bad in [
        "KEYS *",
        "CONFIG GET requirepass",
        "SELECT 0",
        "NO_SUCH_CMD x",
    ] {
        let err = safety.run_redis_console(&rw_id, bad).await.unwrap_err();
        assert_eq!(err.code, ErrorCode::Blocked, "{bad}");
    }

    // 5. RENAMENX 遇同名键报 Conflict 且不覆盖；合法重命名成功
    let dup_rename = safety
        .propose_redis_mutation(
            &rw_id,
            &RedisMutation::RenameKey {
                key: k_str.clone(),
                new_key: k_hash.clone(),
                overwrite: false,
            },
        )
        .await
        .unwrap();
    let conflict = safety
        .confirm(&dup_rename.id, &Acknowledgment::default())
        .await
        .unwrap_err();
    assert_eq!(conflict.code, ErrorCode::Conflict);

    let ok_rename = safety
        .propose_redis_mutation(
            &rw_id,
            &RedisMutation::RenameKey {
                key: k_str.clone(),
                new_key: k_renamed.clone(),
                overwrite: false,
            },
        )
        .await
        .unwrap();
    safety
        .confirm(&ok_rename.id, &Acknowledgment::default())
        .await
        .unwrap();
    assert!(verifier.inspect_key(&k_renamed, None).await.is_ok());

    // 6. 切库漂移拦截：在 db4 出提议，切到 db5 后确认必须被拒、不新增审计记录，且 db4 键仍在！
    let history_before_drift = safety.history(Some(&rw_id), 100).unwrap().len();
    let drift_p = safety
        .propose_redis_mutation(
            &rw_id,
            &RedisMutation::DeleteKey {
                key: k_renamed.clone(),
            },
        )
        .await
        .unwrap();
    assert_eq!(drift_p.level, Level::L2);
    assert_eq!(
        drift_p.confirmation_phrase.as_deref(),
        Some(k_renamed.as_str())
    );
    rw_sess.select_db(5).await.unwrap();
    let drift_err = safety
        .confirm(
            &drift_p.id,
            &Acknowledgment {
                phrase: Some(k_renamed.clone()),
            },
        )
        .await
        .unwrap_err();
    assert_eq!(drift_err.code, ErrorCode::Conflict);
    assert_eq!(
        safety.history(Some(&rw_id), 100).unwrap().len(),
        history_before_drift,
        "切库漂移应在记审计之前由闸门拦截"
    );
    // 驱动层直接调用同样拒绝 expected_db 不一致
    let driver_drift = rw_sess
        .exec_guarded_write(4, &[b"DEL".to_vec(), k_renamed.as_bytes().to_vec()])
        .await
        .unwrap_err();
    assert_eq!(driver_drift.code, ErrorCode::Conflict);
    // 键仍在 db4 毫发无损
    assert!(verifier.inspect_key(&k_renamed, None).await.is_ok());
    rw_sess.select_db(4).await.unwrap();

    // 7. L2 删键：输错键名拒执行，输对键名才删除
    let del_p = safety
        .propose_redis_mutation(
            &rw_id,
            &RedisMutation::DeleteKey {
                key: k_renamed.clone(),
            },
        )
        .await
        .unwrap();
    let wrong_phrase = safety
        .confirm(
            &del_p.id,
            &Acknowledgment {
                phrase: Some("wrong-key".into()),
            },
        )
        .await
        .unwrap_err();
    assert_eq!(wrong_phrase.code, ErrorCode::Confirmation);
    // 提议已被一次性消费，原键仍在
    assert!(verifier.inspect_key(&k_renamed, None).await.is_ok());

    // 重新发起并输对键名删除全部测试键
    for k in [&k_renamed, &k_hash, &k_list, &k_set, &k_zset, &k_stream] {
        let p = safety
            .propose_redis_mutation(&rw_id, &RedisMutation::DeleteKey { key: k.clone() })
            .await
            .unwrap();
        safety
            .confirm(
                &p.id,
                &Acknowledgment {
                    phrase: Some(k.clone()),
                },
            )
            .await
            .unwrap();
    }
    assert!(verifier.inspect_key(&k_renamed, None).await.is_err());

    // 8. 核对本地审计库真实记下了 Redis 写操作与失败记录
    let history = safety.history(Some(&rw_id), 50).unwrap();
    assert!(
        history
            .iter()
            .any(|r| r.source == Source::Redis && r.status == Status::Committed),
        "审计库应记录已提交的 Redis 变更"
    );
    assert!(
        history
            .iter()
            .any(|r| r.source == Source::Redis && r.status == Status::Failed),
        "RENAMENX 冲突应记录为 Failed"
    );

    // 9. 重连使旧提议作废
    let stale = safety
        .propose_redis_mutation(
            &rw_id,
            &RedisMutation::SetString {
                key: format!("{prefix}stale"),
                value: "1".into(),
                ttl_secs: Some(10),
                keep_ttl: false,
            },
        )
        .await
        .unwrap();
    connections.connect(&rw_id).await.unwrap();
    let stale_err = safety
        .confirm(&stale.id, &Acknowledgment::default())
        .await
        .unwrap_err();
    assert_eq!(stale_err.code, ErrorCode::ProposalExpired);
}

#[tokio::test]
async fn broken_audit_db_blocks_redis_writes_fail_closed() {
    let Some((f, _tls_port)) = DbFixture::redis() else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    // 写一个损坏的审计库文件
    std::fs::write(dir.path().join("harbor.db"), b"not-a-sqlite-file").unwrap();
    let (connections, safety) = make_services(dir.path());
    let id = save_redis_conn(
        &connections,
        "损坏审计测试 Redis",
        redis_target(&f, f.port, SslMode::Disabled, "4"),
        &f.password,
        false,
    );
    connections.connect(&id).await.unwrap();

    // 只读命令照常可用
    let ok = safety.run_redis_console(&id, "PING").await.unwrap();
    assert!(matches!(ok, RedisConsoleOutcome::Read { .. }));

    // 任何写提议（结构化或控制台）在审计库损坏时必须 fail-closed 拒绝
    let err1 = safety
        .propose_redis_mutation(
            &id,
            &RedisMutation::SetString {
                key: "should-not-write".into(),
                value: "1".into(),
                ttl_secs: Some(10),
                keep_ttl: false,
            },
        )
        .await
        .unwrap_err();
    assert_eq!(err1.code, ErrorCode::Config);

    let err2 = safety
        .run_redis_console(&id, "SET should-not-write 1")
        .await
        .unwrap_err();
    assert_eq!(err2.code, ErrorCode::Config);
}

#[tokio::test]
async fn audit_regression_cases_policy_binary_keys_whitespace_l3_and_acl_user() {
    let Some((f, _tls_port)) = DbFixture::redis() else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let (connections, safety) = make_services(dir.path());
    let prefix = format!("reg:{}:", Uuid::new_v4().simple());

    // 1. 显式用户名 + 空密码连带 requirepass 的实例，必须发 AUTH 并因认证失败被拒（不能静默退化）
    let mut acl_target = redis_target(&f, f.port, SslMode::Disabled, "4");
    acl_target.user = "nonexistent_acl_user".to_string();
    let acl_err = RedisDriver::connect_with_limits(
        &acl_target,
        &Secrets::default(),
        false,
        SessionLimits::default(),
    )
    .await
    .err()
    .expect("显式用户名 + 空密码必须触发 AUTH 并被拒");
    assert_eq!(acl_err.code, ErrorCode::Connection, "{acl_err:?}");

    let rw_id = save_redis_conn(
        &connections,
        "回归测试 Redis",
        redis_target(&f, f.port, SslMode::Disabled, "4"),
        &f.password,
        false,
    );
    let ro_id = save_redis_conn(
        &connections,
        "回归只读 Redis",
        redis_target(&f, f.port, SslMode::Disabled, "4"),
        &f.password,
        true,
    );
    connections.connect(&rw_id).await.unwrap();
    connections.connect(&ro_id).await.unwrap();
    let rw_sess = connections.redis_session(&rw_id).unwrap();

    // 2. H1/H2/H3 策略回归：COPY DB / EVAL / FCALL 阻断；PFCOUNT 仅非只读且走 L1；GETDEL / EXPIRE 0 / MSET 走 L2
    for bad in [
        format!("COPY {prefix}a {prefix}b DB 5"),
        r#"EVAL "return 1" 0"#.to_string(),
        r#"EVAL_RO "return 1" 0"#.to_string(),
        "FCALL myfn 0".to_string(),
    ] {
        let err = safety.run_redis_console(&rw_id, &bad).await.unwrap_err();
        assert_eq!(err.code, ErrorCode::Blocked, "{bad}");
    }
    let pf_ro_err = safety
        .run_redis_console(&ro_id, &format!("PFCOUNT {prefix}hll"))
        .await
        .unwrap_err();
    assert_eq!(pf_ro_err.code, ErrorCode::Blocked);
    let pf_rw = safety
        .run_redis_console(&rw_id, &format!("PFCOUNT {prefix}hll"))
        .await
        .unwrap();
    match pf_rw {
        RedisConsoleOutcome::Proposed { proposal } => {
            assert_eq!(proposal.level, Level::L1);
            safety.discard(&proposal.id);
        }
        other => panic!("PFCOUNT 必须作为 L1 提议：{other:?}"),
    }

    let k1 = format!("{prefix}m1");
    let k2 = format!("{prefix}m2");
    let mset_out = safety
        .run_redis_console(&rw_id, &format!("MSET {k1} v1 {k2} v2"))
        .await
        .unwrap();
    match mset_out {
        RedisConsoleOutcome::Proposed { proposal } => {
            assert_eq!(proposal.level, Level::L2);
            assert!(proposal.tables.contains(&k1) && proposal.tables.contains(&k2));
            safety.discard(&proposal.id);
        }
        other => panic!("多键 MSET 必须为 L2：{other:?}"),
    }

    for cmd in [
        format!("GETDEL {k1}"),
        format!("EXPIRE {k1} 0"),
        format!("COPY {k1} {k2} REPLACE"),
    ] {
        let out = safety.run_redis_console(&rw_id, &cmd).await.unwrap();
        match out {
            RedisConsoleOutcome::Proposed { proposal } => {
                assert_eq!(proposal.level, Level::L2, "{cmd}");
                safety.discard(&proposal.id);
            }
            other => panic!("{cmd} 必须为 L2：{other:?}"),
        }
    }

    // 3. M3 回归：>256 KiB 中文多字节大字符串截断时必须仍识别为文本（binary == false）
    let big_key = format!("{prefix}big_zh");
    let big_val = "汉".repeat(90_000); // 270,000 bytes > 262,144
    let p = safety
        .propose_redis_mutation(
            &rw_id,
            &RedisMutation::SetString {
                key: big_key.clone(),
                value: big_val.clone(),
                ttl_secs: Some(120),
                keep_ttl: false,
            },
        )
        .await
        .unwrap();
    safety
        .confirm(&p.id, &Acknowledgment::default())
        .await
        .unwrap();
    let detail = rw_sess.inspect_key(&big_key, None).await.unwrap();
    match detail.value {
        RedisValue::String {
            text,
            binary,
            bytes,
            truncated,
        } => {
            assert!(!binary, "大中文字符串截断不能误判二进制");
            assert!(truncated);
            assert_eq!(bytes, big_val.len());
            assert!(text.ends_with('汉'));
        }
        other => panic!("{other:?}"),
    }
    let del_big = safety
        .propose_redis_mutation(
            &rw_id,
            &RedisMutation::DeleteKey {
                key: big_key.clone(),
            },
        )
        .await
        .unwrap();
    safety
        .confirm(
            &del_big.id,
            &Acknowledgment {
                phrase: Some(big_key),
            },
        )
        .await
        .unwrap();

    // 4. M2 回归：带首尾空白的键名在 L2 确认时退回 db4，避免因 trim 永远无法删除
    let spaced_key = format!(" {prefix}spaced ");
    let p_set = safety
        .propose_redis_mutation(
            &rw_id,
            &RedisMutation::SetString {
                key: spaced_key.clone(),
                value: "v".into(),
                ttl_secs: Some(120),
                keep_ttl: false,
            },
        )
        .await
        .unwrap();
    safety
        .confirm(&p_set.id, &Acknowledgment::default())
        .await
        .unwrap();
    let p_del = safety
        .propose_redis_mutation(
            &rw_id,
            &RedisMutation::DeleteKey {
                key: spaced_key.clone(),
            },
        )
        .await
        .unwrap();
    assert_eq!(p_del.confirmation, Confirmation::DatabaseName);
    assert_eq!(p_del.confirmation_phrase.as_deref(), Some("db4"));
    safety
        .confirm(
            &p_del.id,
            &Acknowledgment {
                phrase: Some("db4".into()),
            },
        )
        .await
        .unwrap();
    assert!(rw_sess.inspect_key(&spaced_key, None).await.is_err());

    // 5. M3 回归：非 UTF-8 原始键名在 SCAN 中可见且标记 binary_key = true
    let mut raw_key = prefix.as_bytes().to_vec();
    raw_key.extend_from_slice(&[0xff, 0xfe, b'k']);
    rw_sess
        .exec_guarded_write(4, &[b"SET".to_vec(), raw_key.clone(), b"bin".to_vec()])
        .await
        .unwrap();
    let scanned = rw_sess
        .scan_keys(None, Some(&format!("{prefix}*")), Some(100), None)
        .await
        .unwrap();
    assert!(
        scanned.keys.iter().any(|k| k.binary_key),
        "非 UTF-8 键不能被 SCAN 静默吞掉：{:?}",
        scanned.keys
    );
    rw_sess
        .exec_guarded_write(4, &[b"DEL".to_vec(), raw_key])
        .await
        .unwrap();

    // 6. L3 回归：在独立 db7 上 FLUSHDB 需输入 db7，输错拒执行、输对才清空
    let db7_id = save_redis_conn(
        &connections,
        "L3 测试 Redis",
        redis_target(&f, f.port, SslMode::Disabled, "7"),
        &f.password,
        false,
    );
    connections.connect(&db7_id).await.unwrap();
    let db7_sess = connections.redis_session(&db7_id).unwrap();
    db7_sess
        .exec_guarded_write(7, &[b"SET".to_vec(), b"tmp_l3".to_vec(), b"1".to_vec()])
        .await
        .unwrap();
    let flush_out = safety.run_redis_console(&db7_id, "FLUSHDB").await.unwrap();
    let RedisConsoleOutcome::Proposed { proposal } = flush_out else {
        panic!("FLUSHDB 必须出提议");
    };
    assert_eq!(proposal.level, Level::L3);
    assert_eq!(proposal.confirmation, Confirmation::DatabaseName);
    assert_eq!(proposal.confirmation_phrase.as_deref(), Some("db7"));
    let wrong = safety
        .confirm(
            &proposal.id,
            &Acknowledgment {
                phrase: Some("db4".into()),
            },
        )
        .await
        .unwrap_err();
    assert_eq!(wrong.code, ErrorCode::Confirmation);
    assert!(db7_sess.inspect_key("tmp_l3", None).await.is_ok());

    let flush_out2 = safety.run_redis_console(&db7_id, "FLUSHDB").await.unwrap();
    let RedisConsoleOutcome::Proposed { proposal: p2 } = flush_out2 else {
        panic!("FLUSHDB 必须出提议");
    };
    safety
        .confirm(
            &p2.id,
            &Acknowledgment {
                phrase: Some("db7".into()),
            },
        )
        .await
        .unwrap();
    assert!(db7_sess.inspect_key("tmp_l3", None).await.is_err());
}
