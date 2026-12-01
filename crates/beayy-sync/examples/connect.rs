//! 命令行连一个坚果云目录（不碰钥匙串、不影响本机 Beayy 的同步配置）：
//! cargo run -q -p beayy-sync --example connect -- <数据目录> <邮箱> <应用密码> [同步目录]
//! 配置写进 <数据目录>/sync/config.json，用完可删。
fn main() {
    let a: Vec<String> = std::env::args().collect();
    if a.len() < 4 {
        eprintln!("用法：connect <数据目录> <邮箱> <应用密码> [同步目录，默认 /Beayy]");
        std::process::exit(2);
    }
    let root = std::path::Path::new(&a[1]);
    // 配置只写进 <数据目录>：不设这个，Mac 上会写进全机共用的钥匙串，把本机 Beayy 的配置换掉
    std::env::set_var("BEAYY_DATA_ROOT", root);
    let cfg = beayy_sync::dav::DavConfig {
        base: "https://dav.jianguoyun.com/dav/".into(),
        user: a[2].clone(),
        pass: a[3].clone(),
        root: a.get(4).cloned().unwrap_or_else(|| "/Beayy".into()),
    };
    match beayy_sync::connect(root, cfg, "cli-connect") {
        Ok(c) => println!("已连接（{}），网盘上已有 {} 个文件", if c.created { "新建" } else { "加入" }, c.existing_files),
        Err(e) => {
            eprintln!("没连上：{e}");
            std::process::exit(1);
        }
    }
}
