use std::path::PathBuf;

use super::export_target;

fn temp_dir() -> PathBuf {
    let dir = std::env::temp_dir().join(format!("dbharbor-export-target-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// 对话框给回一个已有的文件：用户在面板里同意过替换。
#[test]
fn an_existing_file_from_the_panel_can_be_replaced() {
    let dir = temp_dir();
    let existing = dir.join("结果.csv");
    std::fs::write(&existing, "old").unwrap();
    let target = export_target(&mut existing.clone(), &["csv"]).unwrap();
    assert_eq!(target.path, existing.to_str().unwrap());
    assert!(target.overwrite);
    std::fs::remove_dir_all(dir).unwrap();
}

/// 补扩展名之后才撞上的同名文件：面板没有问过，不能替换。
#[test]
fn a_file_hit_only_by_adding_the_extension_is_not_replaced() {
    let dir = temp_dir();
    std::fs::write(dir.join("结果.csv"), "old").unwrap();
    let mut picked = dir.join("结果");
    let target = export_target(&mut picked, &["csv"]).unwrap();
    assert!(target.path.ends_with("结果.csv"));
    assert!(!target.overwrite);
    std::fs::remove_dir_all(dir).unwrap();
}

/// 新文件：补上扩展名，不需要替换。
#[test]
fn a_new_file_gets_its_extension() {
    let dir = temp_dir();
    let mut picked = dir.join("结果");
    let target = export_target(&mut picked, &["csv"]).unwrap();
    assert!(target.path.ends_with("结果.csv"));
    assert!(!target.overwrite);
    assert!(!PathBuf::from(&target.path).exists());
    std::fs::remove_dir_all(dir).unwrap();
}
