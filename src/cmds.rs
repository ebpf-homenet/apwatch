//! 发往 AP 的全部命令。只读白名单：程序里任何发往 AP 的命令都必须经由本模块构造。
//!
//! TP-Link 的 tty 行缓冲约 255 字节，单条命令（含哨兵包裹）要远低于这个长度。

/// 快速一轮的分段标记：一条命令里依次执行几段，段与段之间 `echo` 一行标记，本地按标记切开。
/// 2026-12-05 用户决定把每轮 6 条命令合成 2 次往返，省掉 AP 上多余的回显、哨兵和提示符往返；
/// AP 的 tty 行缓冲约 255 字节，合成一条会超长，所以分两组。
pub const MARK: [&str; 2] = ["@A1", "@A2"];
/// 两个射频的计数 + 系统状态（uptime、负载、墙钟、CPU 计数、内存、两个射频接口的收发字节），三段。
/// 系统状态放最后：整段输出到齐时记的时刻离读 /proc/net/dev 最近，吞吐量按它算。
pub const RADIO_SYS: &str = "apstats -r -i wifi0;echo @A1;apstats -r -i wifi1;echo @A2;cat /proc/uptime /proc/loadavg;date +%s;head -1 /proc/stat;head -5 /proc/meminfo;grep ath /proc/net/dev";
/// 两个频段的客户端列表，两段；只取每台设备的首行，省掉约四分之三的输出。
pub const WLAN: &str = "wlanconfig ath0 list | grep '^[0-9a-f][0-9a-f]:';echo @A1;wlanconfig ath1 list | grep '^[0-9a-f][0-9a-f]:'";
/// 当前信道、频宽、发射功率。2026-12-05 起随慢速一轮（默认 5 分钟）；启动或重连后首轮随快速一轮先取一次。
pub const IW: &str = "iw dev ath0 info;iw dev ath1 info";
pub const VAP: [&str; 2] = ["apstats -v -i ath0", "apstats -v -i ath1"];
pub const THERM: [&str; 2] = ["thermaltool -i wifi0 -get", "thermaltool -i wifi1 -get"];
/// 只取 iwconfig 首行（ESSID）；第二行起含密钥，不让它离开 AP。
pub const SSID: &str = "iwconfig ath0|head -1;iwconfig ath1|head -1;cfg80211tool ath0 get_mode;cfg80211tool ath1 get_mode";
/// 内核日志增量；`-c` 会清空缓冲，绝不使用。
pub const DMESG_TAIL: &str = "dmesg | tail -n 40";
/// 连上后补一次全量日志，约 126KB，只在新会话开始时执行。
pub const DMESG_FULL: &str = "dmesg";

/// 单客户端统计。MAC 校验不通过返回 None，绝不拼接未校验的输入。
pub fn sta(mac: &str) -> Option<String> {
    valid_mac(mac).then(|| format!("apstats -s -m {}", mac.to_ascii_lowercase()))
}

pub fn valid_mac(mac: &str) -> bool {
    let b = mac.as_bytes();
    b.len() == 17
        && b.iter().enumerate().all(|(i, c)| {
            if i % 3 == 2 {
                *c == b':'
            } else {
                c.is_ascii_hexdigit()
            }
        })
}

/// 按分段标记切开合并命令的输出，返回 N 段。标记在行尾即可（前一段输出末尾没有换行时标记会粘在那一行）。
/// 少了任何一个标记返回 None：宁可整组作废，也不把后面的输出错算进前一段（比如 5G 计数写进 2.4G）。
pub fn split<const N: usize>(text: &str) -> Option<[&str; N]> {
    let mut out = [""; N];
    let mut rest = text;
    for (i, slot) in out.iter_mut().enumerate() {
        if i + 1 == N {
            *slot = rest;
            break;
        }
        let (end, after) = find_mark(rest, MARK.get(i)?)?;
        *slot = &rest[..end];
        rest = &rest[after..];
    }
    Some(out)
}

/// 行尾的 mark 在 text 里的位置：(标记起点, 下一行行首)。
fn find_mark(text: &str, mark: &str) -> Option<(usize, usize)> {
    let mut at = 0;
    for line in text.split_inclusive('\n') {
        let t = line.trim_end();
        if t.ends_with(mark) {
            return Some((at + t.len() - mark.len(), at + line.len()));
        }
        at += line.len();
    }
    None
}

/// 所有固定命令，供页面展示和测试使用。
pub fn all_fixed() -> Vec<&'static str> {
    let mut v = vec![RADIO_SYS, WLAN, IW, SSID, DMESG_TAIL, DMESG_FULL];
    v.extend(VAP);
    v.extend(THERM);
    v
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 只读守卫：每条命令里的每个程序都必须是只读程序，参数不能带写入类子命令。
    fn read_only(cmd: &str) -> bool {
        const PROGS: [&str; 13] = [
            "cat", "date", "head", "grep", "iw", "wlanconfig", "apstats", "thermaltool", "iwconfig",
            "cfg80211tool", "dmesg", "tail", "echo",
        ];
        cmd.split([';', '|']).all(|part| {
            let w: Vec<&str> = part.split_whitespace().collect();
            let Some(p) = w.first() else { return false };
            if !PROGS.contains(p) {
                return false;
            }
            match *p {
                "dmesg" => w.len() == 1,
                // 只允许输出分段标记
                "echo" => w.len() == 2 && MARK.contains(&w[1]),
                "iw" => w.len() == 4 && w[1] == "dev" && w[3] == "info",
                "wlanconfig" => w.len() == 3 && w[2] == "list",
                "cfg80211tool" => w.len() == 3 && w[2].starts_with("get_"),
                "thermaltool" => w.last() == Some(&"-get"),
                "iwconfig" => w.len() == 2,
                "apstats" => !w.iter().any(|a| a.starts_with("-c") || *a == "-R"),
                _ => true,
            }
        })
    }

    #[test]
    fn every_command_is_read_only() {
        for c in all_fixed() {
            assert!(read_only(c), "非只读命令: {c}");
            assert!(c.len() < 200, "命令过长: {c}");
        }
        assert!(read_only(&sta("02:00:00:00:00:11").unwrap()));
    }

    #[test]
    fn mac_validation_blocks_injection() {
        assert!(sta("02:00:00:00:00:11").is_some());
        for bad in ["02:00:00:00:00:1", "02:00:00:00:00:11;reboot", "02:00:00:00:00:1;", "$(reboot)", "", "02-00-00-00-00-11"] {
            assert!(sta(bad).is_none(), "{bad}");
        }
    }

    #[test]
    fn split_by_marks() {
        assert_eq!(split::<3>("x\ny\n@A1\nr0\n@A2\nr1\n"), Some(["x\ny\n", "r0\n", "r1\n"]));
        // 前一段为空、末尾没有换行（标记粘在行尾）
        assert_eq!(split::<2>("@A1\n02:00:00:00:00:11 1\n"), Some(["", "02:00:00:00:00:11 1\n"]));
        assert_eq!(split::<3>("x@A1\nr0@A2\nr1"), Some(["x", "r0", "r1"]));
        // 缺标记整组作废，不错位
        assert_eq!(split::<3>("r0\nr1\n@A2\nsys\n"), None);
        assert_eq!(split::<3>("r0\n@A1\nr1\nsys\n"), None);
        assert_eq!(split::<2>("w0\nw1\n"), None);
    }

    #[test]
    fn guard_rejects_writes() {
        for bad in ["echo x > /tmp/a", "echo @A1 >/tmp/a", "dmesg -c", "iwpriv ath1 set_mode 11a", "cfg80211tool ath1 s_mode 1", "reboot", "wifitool ath1 x"] {
            assert!(!read_only(bad), "{bad}");
        }
    }
}
