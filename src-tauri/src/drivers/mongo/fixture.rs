//! 依赖真实 Docker 夹具（`dbharbor-mongo` + 双跳 SSH + TLS）的 MongoDB 端到端集成测试。
//!
//! 遵循独立验证原则：所有写入操作完成后另开一条独立的 `MongoDriver` 核对真实落盘状态，
//! 并核对本地审计库 `harbor.db` 的持久化记录。

use std::sync::Arc;

use uuid::Uuid;

use crate::{
    drivers::{
        endpoint::{Secrets, ServerTarget, SslMode, SslSettings},
        fixture::DbFixture,
        mongo::{
            policy::{CompiledMongoOp, MongoMutation},
            MongoAggregateRequest, MongoDriver, MongoFindRequest,
        },
        SessionLimits,
    },
    error::ErrorCode,
    safety::{
        audit::{Source, Status},
        service::{Acknowledgment, Confirmation, MongoAggregateOutcome},
        SafetyService,
    },
    sql::Level,
    vault::{
        ConnectionInput, ConnectionSecrets, ConnectionService, ConnectionTarget, MemorySecrets,
        SettingsService,
    },
};

fn mongo_target(f: &DbFixture, ssl: SslMode, database: &str) -> ServerTarget {
    let ca_file = (ssl == SslMode::CustomCa).then(|| f.ca_file.to_string_lossy().into_owned());
    ServerTarget {
        host: f.host.clone(),
        port: f.port,
        user: f.user.clone(),
        database: database.to_string(),
        ssl: SslSettings { mode: ssl, ca_file },
        ssh: None,
    }
}

fn mongo_secrets(f: &DbFixture) -> Secrets {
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

fn save_mongo_conn(
    connections: &ConnectionService,
    name: &str,
    target: ServerTarget,
    auth_source: Option<&str>,
    password: &str,
    read_only: bool,
) -> String {
    let saved = connections
        .save(
            ConnectionInput {
                id: None,
                name: name.to_string(),
                color: Some("green".to_string()),
                favorite: false,
                read_only,
                target: ConnectionTarget::Mongo {
                    server: target,
                    auth_source: auth_source.map(str::to_string),
                },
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
async fn auth_tls_modes_and_double_jump_ssh_tunnel_work_against_real_mongo() {
    let Some(f) = DbFixture::mongo() else {
        return;
    };
    let limits = SessionLimits::default();

    // 1. 错误密码与无密码必须认证失败，且报错不泄露密码
    let plain = mongo_target(&f, SslMode::Disabled, "dbharbor");
    let bad_pw = "wrong-mongo-secret-999";
    let err = MongoDriver::connect_with_limits(
        &plain,
        Some("admin"),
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

    let mut no_auth = plain.clone();
    no_auth.user = String::new();
    let no_pw_err =
        MongoDriver::connect_with_limits(&no_auth, None, &Secrets::default(), false, limits)
            .await
            .err()
            .expect("无凭据连带 --auth 的 MongoDB 必须被拒");
    assert_eq!(no_pw_err.code, ErrorCode::Connection, "{no_pw_err:?}");

    // 2. 四档 TLS：Disabled / Preferred / CustomCa 成功；WrongCa / Required 拒绝自签 CA
    let d_plain =
        MongoDriver::connect_with_limits(&plain, Some("admin"), &mongo_secrets(&f), false, limits)
            .await
            .expect("Disabled 明文应成功");
    assert!(
        d_plain.engine_label().starts_with("MongoDB 7"),
        "{}",
        d_plain.engine_label()
    );

    let pref = mongo_target(&f, SslMode::Preferred, "dbharbor");
    let _ =
        MongoDriver::connect_with_limits(&pref, Some("admin"), &mongo_secrets(&f), false, limits)
            .await
            .expect("Preferred 连 allowTLS 应加密成功");

    let custom = mongo_target(&f, SslMode::CustomCa, "dbharbor");
    let d_tls =
        MongoDriver::connect_with_limits(&custom, Some("admin"), &mongo_secrets(&f), false, limits)
            .await
            .expect("CustomCa 连 allowTLS 应验证 CA 成功");
    let ov = d_tls.overview().await.unwrap();
    assert!(ov.version.starts_with('7'));

    let mut wrong_ca = mongo_target(&f, SslMode::CustomCa, "dbharbor");
    wrong_ca.ssl.ca_file = Some(f.wrong_ca_file.to_string_lossy().into_owned());
    let err = MongoDriver::connect_with_limits(
        &wrong_ca,
        Some("admin"),
        &mongo_secrets(&f),
        false,
        limits,
    )
    .await
    .err()
    .expect("错误 CA 必须被拒");
    assert_eq!(err.code, ErrorCode::Tls, "{err:?}");

    let req_tls = mongo_target(&f, SslMode::Required, "dbharbor");
    let err = MongoDriver::connect_with_limits(
        &req_tls,
        Some("admin"),
        &mongo_secrets(&f),
        false,
        limits,
    )
    .await
    .err()
    .expect("Required 拒绝自签名 CA");
    assert_eq!(err.code, ErrorCode::Tls, "{err:?}");

    // 3. 双跳 SSH 隧道 + CustomCa TLS（验证 TlsBridge 以 dbharbor-mongo 作为 SNI 与证书 SAN）
    if f.ssh.is_some() {
        let tun_target = f.tunnel_target(f.key_auth(), true);
        let tun_secrets = f.tunnel_secrets();
        let d_tun = MongoDriver::connect_with_limits(
            &tun_target,
            Some("admin"),
            &tun_secrets,
            false,
            limits,
        )
        .await
        .expect("双跳 SSH + CustomCa TLS 连接内部 MongoDB 应成功");
        let ov = d_tun.overview().await.unwrap();
        assert!(ov.engine.starts_with("MongoDB 7"));
    }
}

#[tokio::test]
async fn crud_extjson_readonly_aggregation_and_safety_gate_end_to_end() {
    let Some(f) = DbFixture::mongo() else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let (connections, safety) = make_services(dir.path());
    let db_name = format!("t_m_{}", &Uuid::new_v4().simple().to_string()[..12]);
    let coll_name = "orders";
    let out_coll = "orders_summary";

    let rw_id = save_mongo_conn(
        &connections,
        "测试 MongoDB",
        mongo_target(&f, SslMode::CustomCa, &db_name),
        Some("admin"),
        &f.password,
        false,
    );
    let ro_id = save_mongo_conn(
        &connections,
        "只读 MongoDB",
        mongo_target(&f, SslMode::CustomCa, &db_name),
        Some("admin"),
        &f.password,
        true,
    );
    let status = connections.connect(&rw_id).await.unwrap();
    assert!(status.engine.starts_with("MongoDB"));
    assert!(!status.read_only);
    connections.connect(&ro_id).await.unwrap();

    // 独立验证连接
    let verifier = MongoDriver::connect_with_limits(
        &mongo_target(&f, SslMode::Disabled, &db_name),
        Some("admin"),
        &mongo_secrets(&f),
        false,
        SessionLimits::default(),
    )
    .await
    .unwrap();

    // 1. 建集合 + 插入含多种 BSON 类型（Int32 / Int64 / Date / Decimal128 / 自动 ObjectId）的文档
    let p_create = safety
        .propose_mongo_mutation(
            &rw_id,
            &MongoMutation::CreateCollection {
                database: db_name.clone(),
                collection: coll_name.into(),
            },
        )
        .await
        .unwrap();
    assert_eq!(p_create.level, Level::L1);
    assert_eq!(p_create.source, Source::Mongo);
    safety
        .confirm(&p_create.id, &Acknowledgment::default())
        .await
        .unwrap();

    for doc_json in [
        r#"{"_id":{"$numberInt":"101"},"city":"北京","status":"paid","amount":{"$numberDecimal":"199.50"},"createdAt":{"$date":"2026-12-01T08:00:00Z"}}"#,
        r#"{"_id":{"$numberLong":"102"},"city":"北京","status":"paid","amount":{"$numberDecimal":"300.50"}}"#,
        r#"{"city":"上海","status":"draft","amount":50}"#,
    ] {
        let p = safety
            .propose_mongo_mutation(
                &rw_id,
                &MongoMutation::InsertDocument {
                    database: db_name.clone(),
                    collection: coll_name.into(),
                    document: doc_json.into(),
                },
            )
            .await
            .unwrap();
        assert_eq!(p.level, Level::L1);
        let rep = safety
            .confirm(&p.id, &Acknowledgment::default())
            .await
            .unwrap();
        assert_eq!(rep.rows_affected, 1);
    }

    // 独立核对集合列表、索引列表与筛选排序查询
    let colls = verifier.list_collections(&db_name).await.unwrap();
    assert!(colls
        .iter()
        .any(|c| c.name == coll_name && c.estimated_count == 3));
    let idxs = verifier
        .collection_indexes(&db_name, coll_name)
        .await
        .unwrap();
    assert!(idxs.iter().any(|i| i.name == "_id_"));

    let found = verifier
        .find_documents(&MongoFindRequest {
            database: db_name.clone(),
            collection: coll_name.into(),
            filter_json: r#"{"status":"paid"}"#.into(),
            sort_json: r#"{"_id":1}"#.into(),
            page: 0,
            page_size: 10,
        })
        .await
        .unwrap();
    assert_eq!(found.total, 2);
    assert_eq!(found.documents.len(), 2);
    // 核对 Canonical Extended JSON 精确保留 Int32 vs Int64 `_id`
    assert_eq!(
        found.documents[0].id_json.as_deref(),
        Some(r#"{"$numberInt":"101"}"#)
    );
    assert_eq!(
        found.documents[1].id_json.as_deref(),
        Some(r#"{"$numberLong":"102"}"#)
    );

    // 2. ReplaceDocument 按精确 Canonical `_id` 更新（含 Int64 `_id` 无损编辑往返），且修改 `_id` 与 `$ne` 注入均被拒
    let id_101 = found.documents[0].id_json.clone().unwrap();
    let id_102 = found.documents[1].id_json.clone().unwrap();
    let edit_102 = found.documents[1].edit_json.clone();
    assert!(
        edit_102.contains("$numberLong"),
        "Int64 字段必须以无损 Extended JSON 呈现供编辑：{edit_102}"
    );
    let bad_replace = safety
        .propose_mongo_mutation(
            &rw_id,
            &MongoMutation::ReplaceDocument {
                database: db_name.clone(),
                collection: coll_name.into(),
                id_json: id_101.clone(),
                document: r#"{"_id":{"$numberInt":"999"},"city":"深圳"}"#.into(),
            },
        )
        .await
        .unwrap_err();
    assert_eq!(bad_replace.code, ErrorCode::Validation);

    // _id 操作符注入被拒
    let inj_del = safety
        .propose_mongo_mutation(
            &rw_id,
            &MongoMutation::DeleteDocument {
                database: db_name.clone(),
                collection: coll_name.into(),
                id_json: r#"{"$ne":null}"#.into(),
            },
        )
        .await
        .unwrap_err();
    assert_eq!(inj_del.code, ErrorCode::Validation);

    // 模拟真实 UI 用 edit_json 修改 Int64 `_id: 102` 的文档并回写，验证 `_id` 仍保持 Int64 且替换成功
    let edited_102 = edit_102.replace("北京", "成都");
    let p_rep_i64 = safety
        .propose_mongo_mutation(
            &rw_id,
            &MongoMutation::ReplaceDocument {
                database: db_name.clone(),
                collection: coll_name.into(),
                id_json: id_102.clone(),
                document: edited_102,
            },
        )
        .await
        .unwrap();
    safety
        .confirm(&p_rep_i64.id, &Acknowledgment::default())
        .await
        .unwrap();
    let after_i64 = verifier
        .find_documents(&MongoFindRequest {
            database: db_name.clone(),
            collection: coll_name.into(),
            filter_json: r#"{"_id":{"$numberLong":"102"}}"#.into(),
            sort_json: String::new(),
            page: 0,
            page_size: 5,
        })
        .await
        .unwrap();
    assert_eq!(after_i64.documents.len(), 1);
    assert!(after_i64.documents[0].json.contains("成都"));
    assert_eq!(
        after_i64.documents[0].id_json.as_deref(),
        Some(r#"{"$numberLong":"102"}"#)
    );

    let p_rep = safety
        .propose_mongo_mutation(
            &rw_id,
            &MongoMutation::ReplaceDocument {
                database: db_name.clone(),
                collection: coll_name.into(),
                id_json: id_101.clone(),
                document: r#"{"city":"杭州","status":"paid","amount":250}"#.into(),
            },
        )
        .await
        .unwrap();
    safety
        .confirm(&p_rep.id, &Acknowledgment::default())
        .await
        .unwrap();
    let after_rep = verifier
        .find_documents(&MongoFindRequest {
            database: db_name.clone(),
            collection: coll_name.into(),
            filter_json: r#"{"_id":{"$numberInt":"101"}}"#.into(),
            sort_json: String::new(),
            page: 0,
            page_size: 5,
        })
        .await
        .unwrap();
    assert_eq!(after_rep.documents.len(), 1);
    assert!(after_rep.documents[0].json.contains("杭州"));

    // 3. 聚合管道：L0 只读在可写与只读连接均畅通；高危/未知阶段拦截；$out 仅可写且走 L2 确认
    let ro_agg = safety
        .run_mongo_aggregate(
            &ro_id,
            &MongoAggregateRequest {
                database: db_name.clone(),
                collection: coll_name.into(),
                pipeline_json:
                    r#"[{"$match":{"status":"paid"}},{"$group":{"_id":"$city","cnt":{"$sum":1}}},{"$sort":{"_id":1}}]"#
                        .into(),
                limit: Some(50),
            },
        )
        .await
        .unwrap();
    match ro_agg {
        MongoAggregateOutcome::Read { result } => {
            assert_eq!(result.documents.len(), 2);
            assert!(!result.truncated);
        }
        other => panic!("只读聚合应即时返回：{other:?}"),
    }

    // 危险阶段全部拦下（含 $unionWith/$lookup 偷读 system.users、非字符串 $out.db）
    for bad in [
        r#"[{"$match":{"$where":"1==1"}}]"#,
        r#"[{"$currentOp":{}}]"#,
        r#"[{"$unknownStage":{}}]"#,
        r#"[{"$out":{"db":"admin","coll":"x"}}]"#,
        r#"[{"$out":{"db":{"$symbol":"admin"},"coll":"x"}}]"#,
        r#"[{"$unionWith":"system.users"}]"#,
        r#"[{"$lookup":{"from":"system.users","localField":"a","foreignField":"b","as":"u"}}]"#,
    ] {
        let err = safety
            .run_mongo_aggregate(
                &rw_id,
                &MongoAggregateRequest {
                    database: db_name.clone(),
                    collection: coll_name.into(),
                    pipeline_json: bad.into(),
                    limit: None,
                },
            )
            .await
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::Blocked, "{bad}");
    }

    // $out 在只读连接被闸门与驱动双重硬拒
    let ro_out_err = safety
        .run_mongo_aggregate(
            &ro_id,
            &MongoAggregateRequest {
                database: db_name.clone(),
                collection: coll_name.into(),
                pipeline_json: format!(
                    r#"[{{"$match":{{"status":"paid"}}}},{{"$out":"{out_coll}"}}]"#
                ),
                limit: None,
            },
        )
        .await
        .unwrap_err();
    assert_eq!(ro_out_err.code, ErrorCode::Blocked);

    let ro_sess = connections.mongo_session(&ro_id).unwrap();
    let driver_ro_err = ro_sess
        .exec_guarded_write(&CompiledMongoOp::DropCollection {
            database: db_name.clone(),
            collection: coll_name.into(),
        })
        .await
        .unwrap_err();
    assert_eq!(driver_ro_err.code, ErrorCode::Blocked);

    // $out 在可写连接走 L2 确认并真实落盘到 out_coll
    let out_res = safety
        .run_mongo_aggregate(
            &rw_id,
            &MongoAggregateRequest {
                database: db_name.clone(),
                collection: coll_name.into(),
                pipeline_json: format!(
                    r#"[{{"$match":{{"status":"paid"}}}},{{"$out":"{out_coll}"}}]"#
                ),
                limit: None,
            },
        )
        .await
        .unwrap();
    let MongoAggregateOutcome::Proposed { proposal: out_prop } = out_res else {
        panic!("$out 必须产出 L2 提议");
    };
    assert_eq!(out_prop.level, Level::L2);
    assert_eq!(out_prop.confirmation, Confirmation::TableName);
    assert_eq!(out_prop.confirmation_phrase.as_deref(), Some(out_coll));
    safety
        .confirm(
            &out_prop.id,
            &Acknowledgment {
                phrase: Some(out_coll.into()),
            },
        )
        .await
        .unwrap();
    assert_eq!(
        verifier
            .count_documents(&db_name, out_coll, bson::Document::new())
            .await
            .unwrap(),
        2
    );

    // 4. L2 删单条文档（输错集合名被拒且数据未删；输对集合名才删）
    let del1 = safety
        .propose_mongo_mutation(
            &rw_id,
            &MongoMutation::DeleteDocument {
                database: db_name.clone(),
                collection: coll_name.into(),
                id_json: id_101.clone(),
            },
        )
        .await
        .unwrap();
    assert_eq!(del1.level, Level::L2);
    let wrong_del = safety
        .confirm(
            &del1.id,
            &Acknowledgment {
                phrase: Some("wrong_coll".into()),
            },
        )
        .await
        .unwrap_err();
    assert_eq!(wrong_del.code, ErrorCode::Confirmation);

    let del1_ok = safety
        .propose_mongo_mutation(
            &rw_id,
            &MongoMutation::DeleteDocument {
                database: db_name.clone(),
                collection: coll_name.into(),
                id_json: id_101,
            },
        )
        .await
        .unwrap();
    safety
        .confirm(
            &del1_ok.id,
            &Acknowledgment {
                phrase: Some(coll_name.into()),
            },
        )
        .await
        .unwrap();
    assert_eq!(
        verifier
            .count_documents(&db_name, coll_name, bson::Document::new())
            .await
            .unwrap(),
        2
    );

    // 5. L3 空条件 DeleteMany 需输入数据库名
    let del_all = safety
        .propose_mongo_mutation(
            &rw_id,
            &MongoMutation::DeleteMany {
                database: db_name.clone(),
                collection: coll_name.into(),
                filter_json: "{}".into(),
            },
        )
        .await
        .unwrap();
    assert_eq!(del_all.level, Level::L3);
    assert_eq!(del_all.estimated_rows, 2);
    assert_eq!(del_all.confirmation, Confirmation::DatabaseName);
    assert_eq!(
        del_all.confirmation_phrase.as_deref(),
        Some(db_name.as_str())
    );
    safety
        .confirm(
            &del_all.id,
            &Acknowledgment {
                phrase: Some(db_name.clone()),
            },
        )
        .await
        .unwrap();
    assert_eq!(
        verifier
            .count_documents(&db_name, coll_name, bson::Document::new())
            .await
            .unwrap(),
        0
    );

    // 6. 清理两个测试集合（L2 DropCollection）并校验审计记录 + 重连使旧提议失效
    for c in [coll_name, out_coll] {
        let p_drop = safety
            .propose_mongo_mutation(
                &rw_id,
                &MongoMutation::DropCollection {
                    database: db_name.clone(),
                    collection: c.into(),
                },
            )
            .await
            .unwrap();
        safety
            .confirm(
                &p_drop.id,
                &Acknowledgment {
                    phrase: Some(c.into()),
                },
            )
            .await
            .unwrap();
    }

    let history = safety.history(Some(&rw_id), 50).unwrap();
    assert!(
        history
            .iter()
            .any(|r| r.source == Source::Mongo && r.status == Status::Committed),
        "审计库必须记录已提交的 MongoDB 写入"
    );

    let stale = safety
        .propose_mongo_mutation(
            &rw_id,
            &MongoMutation::CreateCollection {
                database: db_name,
                collection: "never_created".into(),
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
async fn broken_audit_db_blocks_mongo_writes_fail_closed() {
    let Some(f) = DbFixture::mongo() else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("harbor.db"), b"not-a-sqlite-file").unwrap();
    let (connections, safety) = make_services(dir.path());
    let id = save_mongo_conn(
        &connections,
        "损坏审计 MongoDB",
        mongo_target(&f, SslMode::Disabled, "dbharbor"),
        Some("admin"),
        &f.password,
        false,
    );
    connections.connect(&id).await.unwrap();

    // 只读聚合照常可用
    let ok = safety
        .run_mongo_aggregate(
            &id,
            &MongoAggregateRequest {
                database: "dbharbor".into(),
                collection: "missing_coll_readonly_ok".into(),
                pipeline_json: r#"[{"$limit":1}]"#.into(),
                limit: Some(1),
            },
        )
        .await
        .unwrap();
    assert!(matches!(ok, MongoAggregateOutcome::Read { .. }));

    // 写提议与 $out 聚合均 fail-closed 拦截
    let err1 = safety
        .propose_mongo_mutation(
            &id,
            &MongoMutation::CreateCollection {
                database: "dbharbor".into(),
                collection: "should_not_create".into(),
            },
        )
        .await
        .unwrap_err();
    assert_eq!(err1.code, ErrorCode::Config);

    let err2 = safety
        .run_mongo_aggregate(
            &id,
            &MongoAggregateRequest {
                database: "dbharbor".into(),
                collection: "x".into(),
                pipeline_json: r#"[{"$out":"should_not_out"}]"#.into(),
                limit: None,
            },
        )
        .await
        .unwrap_err();
    assert_eq!(err2.code, ErrorCode::Config);
}

#[tokio::test]
async fn least_privilege_single_db_user_works_end_to_end() {
    let Some(f) = DbFixture::mongo() else {
        return;
    };
    let suffix = &uuid::Uuid::new_v4().simple().to_string()[..8];
    let limited_db = format!("lp_db_{suffix}");
    let limited_user = format!("lp_user_{suffix}");
    let limited_pw = format!("LpPass!{suffix}#9");

    // 先用管理员凭据在 limited_db 下建集合、写一条数据，并创建一个仅拥有该单库 readWrite 权限的账号
    let admin = MongoDriver::connect_with_limits(
        &mongo_target(&f, SslMode::Disabled, &limited_db),
        Some("admin"),
        &Secrets {
            password: Some(f.password.clone()),
            ..Default::default()
        },
        false,
        SessionLimits::default(),
    )
    .await
    .unwrap();
    admin
        .client
        .database(&limited_db)
        .collection::<bson::Document>("notes")
        .insert_one(bson::doc! { "_id": 1_i32, "msg": "hello" })
        .await
        .unwrap();
    admin
        .client
        .database(&limited_db)
        .run_command(bson::doc! {
            "createUser": &limited_user,
            "pwd": &limited_pw,
            "roles": [{ "role": "readWrite", "db": &limited_db }],
        })
        .await
        .unwrap();

    // 使用单库最小权限账号连接（无集群 listDatabases / buildInfo 权限）
    let mut lp_target = mongo_target(&f, SslMode::Disabled, &limited_db);
    lp_target.user = limited_user.clone();
    let lp_secrets = Secrets {
        password: Some(limited_pw),
        ..Default::default()
    };
    let lp = MongoDriver::connect_with_limits(
        &lp_target,
        Some(&limited_db),
        &lp_secrets,
        false,
        SessionLimits::default(),
    )
    .await
    .expect("单库最小权限 MongoDB 账号必须能正常连接");

    let ov = lp
        .overview()
        .await
        .expect("单库账号 overview 必须自动回退默认库");
    assert_eq!(ov.default_database, limited_db);
    assert_eq!(ov.databases.len(), 1);
    assert_eq!(ov.databases[0].name, limited_db);
    assert_eq!(lp.count_collections(&limited_db).await.unwrap(), 1);
    let colls = lp.list_collections(&limited_db).await.unwrap();
    assert_eq!(colls.len(), 1);
    assert_eq!(colls[0].name, "notes");
    let page = lp
        .find_documents(&MongoFindRequest {
            database: limited_db.clone(),
            collection: "notes".into(),
            filter_json: String::new(),
            sort_json: String::new(),
            page: 0,
            page_size: 10,
        })
        .await
        .unwrap();
    assert_eq!(page.total, 1);

    // 清理临时账号与库
    let _ = admin
        .client
        .database(&limited_db)
        .run_command(bson::doc! { "dropUser": &limited_user })
        .await;
    let _ = admin.client.database(&limited_db).drop().await;
}
