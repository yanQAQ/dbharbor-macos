use std::path::PathBuf;

use serde_json::json;

use super::{import_file, ImportFile};

fn temp_dir() -> PathBuf {
    let dir = std::env::temp_dir().join(format!("dbharbor-import-file-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// 对话框给回的路径变成要导入的文件：名字不带路径，大小照实。
#[test]
fn a_picked_path_becomes_a_file_with_its_name_and_size() {
    let dir = temp_dir();
    let path = dir.join("客户 2026.csv");
    std::fs::write(&path, "id,name\n1,甲\n").unwrap();
    let file = import_file(path).unwrap();
    assert_eq!(
        file,
        ImportFile {
            path: dir.join("客户 2026.csv").to_str().unwrap().to_string(),
            name: "客户 2026.csv".to_string(),
            bytes: 14,
        }
    );
    std::fs::remove_dir_all(dir).unwrap();
}

/// 文件已经不在了不算这里的事：大小按 0 报，预览时再看一次文件、那时报错。
#[test]
fn a_file_that_is_already_gone_still_reports_its_name() {
    let dir = temp_dir();
    let file = import_file(dir.join("gone.csv")).unwrap();
    assert_eq!((file.name.as_str(), file.bytes), ("gone.csv", 0));
    std::fs::remove_dir_all(dir).unwrap();
}

/// 线上形状：前端按 `path`、`name`、`bytes` 三个字段读。
#[test]
fn the_file_serializes_in_the_shape_the_frontend_expects() {
    let file = ImportFile {
        path: "/tmp/a.csv".to_string(),
        name: "a.csv".to_string(),
        bytes: 12,
    };
    assert_eq!(
        serde_json::to_value(&file).unwrap(),
        json!({"path": "/tmp/a.csv", "name": "a.csv", "bytes": 12})
    );
}
