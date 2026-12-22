//! 上报脚本生成：把官方 `/lib/netifd/dhcp.script` / `dhcpv6.script` 复制一份，
//! 在每条 `proto_init_update "*" 1`（**bound/renew**）之后插入 `proto_set_keep 1`。
//!
//! 为什么不在仓库里放改好的脚本副本：OpenWrt 升级 netifd 后副本就过期了。
//! 旧 shim 用 `sed '/proto_init_update "\*" [01][[:space:]]*$/a proto_set_keep 1'`
//! 运行时生成；这里用等价的行级插入，逻辑收敛成一个纯函数以便单测。

use std::fs;
use std::io;
use std::path::Path;

/// 该行是否需要在其后插入 `proto_set_keep 1`。
///
/// ## 只认 `1`（bound/renew），**不认 `0`（deconfig）
///
/// 官方脚本里：
///
/// - `proto_init_update "*" 1` 在 `setup_interface`（bound/renew）—— 插 keep 后
///   v4/v6 两族各自上报时不会互相抹掉；
/// - `proto_init_update "*" 0` 在 `deconfig_interface`（租约丢失/链路断）——
///   这里**必须保持 0**：接口 down 了，地址/默认路由就该一起清。
///
/// 旧实现把两处都插了 keep（继承自 sed `[01]`），后果是掉线 → deconfig 什么都不删
/// → 重连拿到**新** IPv4（keep 合并，旧地址不删）→ 旧地址 + 旧默认路由残留，
/// 出现双默认路由 / 源地址选错。`files/lib/netifd/proto/modem_pro.sh` 的
/// `teardown` 注释也明确写着「这里不设 keep」。
pub fn needs_keep(line: &str) -> bool {
    let t = line.trim_end_matches([' ', '\t', '\r', '\x0b', '\x0c']);
    t.ends_with("proto_init_update \"*\" 1")
}

/// 对整份脚本文本插入 keep 标记，保留原有换行与行尾格式。
///
/// 返回 `(新文本, 插入条数)`；[`generate`] 用条数做「注入 0 处 =
/// 上游脚本改了格式」的硬校验 —— 双栈方案的前提是两族各自 keep，
/// 一处都注不进去时必须让 setup 失败，而不是静默生成一个会互相抹地址的脚本。
pub fn inject_keep_counted(src: &str) -> (String, usize) {
    let mut out = String::with_capacity(src.len() + 64);
    let mut n = 0;
    for line in src.split_inclusive('\n') {
        match line.strip_suffix('\n') {
            Some(body) => {
                out.push_str(body);
                out.push('\n');
                if needs_keep(body) {
                    out.push_str("proto_set_keep 1\n");
                    n += 1;
                }
            }
            None => {
                // 末尾没有换行的最后一行
                out.push_str(line);
                if needs_keep(line) {
                    out.push_str("\nproto_set_keep 1\n");
                    n += 1;
                }
            }
        }
    }
    (out, n)
}

/// 兼容包装：只要文本。
#[allow(dead_code)]
pub fn inject_keep(src: &str) -> String {
    inject_keep_counted(src).0
}

/// 生成实例专属的上报脚本（权限 0755，与旧 shim 的 `chmod 0755` 一致）。
///
/// 注入 0 处直接报错：说明官方脚本的 `proto_init_update "*" 1` 写法变了，
/// 继续跑下去 v4/v6 会互相抹掉地址（现象是「IPv6 时有时无」，且没有任何日志）。
pub fn generate(src: &str, out: &Path) -> io::Result<()> {
    let text = fs::read_to_string(src)?;
    let (patched, injected) = inject_keep_counted(&text);
    if patched.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "生成的上报脚本为空",
        ));
    }
    if injected == 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "上报脚本 {src} 里没有 `proto_init_update \"*\" 1`，\
                 无法注入 proto_set_keep（双栈会互相抹地址）"
            ),
        ));
    }
    fs::write(out, patched.as_bytes())?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(out, fs::Permissions::from_mode(0o755))?;
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const SRC: &str = "\
#!/bin/sh
[ -n \"$IFACE\" ] && proto_init_update \"*\" 1
proto_send_update \"$INTERFACE\"
[ -n \"$IFACE\" ] && proto_init_update \"*\" 0
proto_send_update \"$INTERFACE\"
";

    #[test]
    fn keeps_bound_but_not_deconfig() {
        let (out, n) = inject_keep_counted(SRC);
        // 只有 bound（1）插入 keep；deconfig（0）保持原样
        assert_eq!(n, 1, "只应在 `\"*\" 1` 后插入");
        assert_eq!(out.matches("proto_set_keep 1").count(), 1);
        assert_eq!(
            out,
            "\
#!/bin/sh
[ -n \"$IFACE\" ] && proto_init_update \"*\" 1
proto_set_keep 1
proto_send_update \"$INTERFACE\"
[ -n \"$IFACE\" ] && proto_init_update \"*\" 0
proto_send_update \"$INTERFACE\"
"
        );
    }

    #[test]
    fn allows_trailing_whitespace() {
        assert!(needs_keep("proto_init_update \"*\" 1  \t"));
        assert!(!needs_keep("proto_init_update \"*\" 0\t"));
    }

    #[test]
    fn ignores_non_matching_lines() {
        assert!(!needs_keep("proto_init_update \"$iface\" 1"));
        assert!(!needs_keep("proto_init_update \"*\" 2"));
        assert!(!needs_keep("proto_init_update \"*\" 11"));
        assert!(!needs_keep("proto_init_update \"*\" 1 # keep"));
        assert!(!needs_keep("proto_init_update \"*\" 0"));
    }

    #[test]
    fn no_match_leaves_text_untouched() {
        let src = "#!/bin/sh\necho hi\n";
        assert_eq!(inject_keep(src), src);
        assert_eq!(inject_keep_counted(src).1, 0);
    }

    #[test]
    fn handles_last_line_without_newline() {
        let out = inject_keep("proto_init_update \"*\" 1");
        assert_eq!(out, "proto_init_update \"*\" 1\nproto_set_keep 1\n");
    }

    #[test]
    fn keeps_indentation_of_following_lines() {
        let src = "  proto_init_update \"*\" 1\n\ttrue\n";
        let out = inject_keep(src);
        assert_eq!(
            out,
            "  proto_init_update \"*\" 1\nproto_set_keep 1\n\ttrue\n"
        );
    }

    #[test]
    fn generate_reports_missing_source() {
        let out = std::env::temp_dir().join("mp-dhcp-test-missing.script");
        let err = generate("/lib/netifd/dhcp.script.not-exist", &out).unwrap_err();
        assert_ne!(err.kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn generate_rejects_script_without_bound_line() {
        let dir = std::env::temp_dir();
        let src = dir.join("mp-dhcp-test-nomatch.script");
        let out = dir.join("mp-dhcp-test-nomatch.out");
        std::fs::write(&src, "#!/bin/sh\necho hi\n").unwrap();
        let err = generate(&src.to_string_lossy(), &out).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        let _ = std::fs::remove_file(src);
        let _ = std::fs::remove_file(out);
    }

    #[test]
    fn generate_writes_patched_script() {
        let dir = std::env::temp_dir();
        let src = dir.join("mp-dhcp-test-ok.script");
        let out = dir.join("mp-dhcp-test-ok.out");
        std::fs::write(&src, SRC).unwrap();
        generate(&src.to_string_lossy(), &out).unwrap();
        let text = std::fs::read_to_string(&out).unwrap();
        assert_eq!(text.matches("proto_set_keep 1").count(), 1);
        let _ = std::fs::remove_file(src);
        let _ = std::fs::remove_file(out);
    }
}
