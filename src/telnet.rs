//! 与 AP 的 telnet 长连接：标准 login → TP-Link 保护 shell(psh) → goash 解锁 → ash。
//!
//! 每条命令用起止哨兵包裹：`echo __S7'B'__;CMD;echo __E7'E'__`。
//! 引号让完整哨兵只出现在 ash 的实际输出中，回显和 tty 折行不会伪造边界。

use anyhow::{bail, Context, Result};
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::time::timeout;

pub struct Session {
    s: TcpStream,
    buf: Vec<u8>,
    /// 读缓冲，常驻复用：每次读不再在栈上清零 16KB
    tmp: Box<[u8]>,
    /// 发送缓冲：命令与回车拼成一次写出，开着 nodelay 时 AP 只收一个包
    out: Vec<u8>,
    seq: u64,
    iac: Iac,
}

pub struct Output {
    pub text: String,
    pub elapsed: Duration,
    pub bytes: usize,
}

impl Session {
    pub async fn connect(addr: &str, password: &str, unlock: &str) -> Result<Self> {
        let s = timeout(Duration::from_secs(8), TcpStream::connect(addr))
            .await
            .context("连接超时")??;
        s.set_nodelay(true).ok();
        let mut me = Session { s, buf: Vec::new(), tmp: vec![0; 16384].into_boxed_slice(), out: Vec::new(), seq: 0, iac: Iac::Data };
        me.expect(&["login:"], 10).await.context("等待 login 提示")?;
        me.send("root").await?;
        me.expect(&["assword:"], 8).await.context("等待口令提示")?;
        me.send(password).await?;
        me.expect(&["# ", "$ ", "psh"], 8).await.context("等待登录完成")?;
        me.send("goash").await?;
        me.expect(&["Sign"], 8).await.context("等待 goash 挑战")?;
        me.read_for(Duration::from_millis(500)).await?;
        me.send(unlock).await?;
        let got = me.expect(&["now in ash", "Password OK"], 10).await.context("等待进入 ash")?;
        if !got.contains("ash") && !got.contains("OK") {
            bail!("goash 解锁失败");
        }
        me.read_for(Duration::from_millis(300)).await?;
        Ok(me)
    }

    async fn send(&mut self, line: &str) -> Result<()> {
        self.out.clear();
        self.out.extend_from_slice(line.as_bytes());
        self.out.extend_from_slice(b"\r\n");
        self.s.write_all(&self.out).await?;
        Ok(())
    }

    /// 读一块数据，拒绝全部 telnet 选项协商，返回去掉 IAC 后的字节数。
    async fn read_some(&mut self, wait: Duration) -> Result<usize> {
        let n = match timeout(wait, self.s.read(&mut self.tmp)).await {
            Err(_) => return Ok(0),
            Ok(r) => r?,
        };
        if n == 0 {
            bail!("AP 关闭了连接");
        }
        let before = self.buf.len();
        let replies = self.iac.decode(&self.tmp[..n], &mut self.buf);
        if !replies.is_empty() {
            self.s.write_all(&replies).await?;
        }
        Ok(self.buf.len() - before)
    }

    async fn read_for(&mut self, d: Duration) -> Result<()> {
        let end = Instant::now() + d;
        while Instant::now() < end {
            self.read_some(end - Instant::now()).await?;
        }
        Ok(())
    }

    async fn expect(&mut self, any: &[&str], secs: u64) -> Result<String> {
        let end = Instant::now() + Duration::from_secs(secs);
        loop {
            let text = String::from_utf8_lossy(&self.buf).to_string();
            if any.iter().any(|p| text.contains(p)) {
                self.buf.clear();
                return Ok(text);
            }
            let now = Instant::now();
            if now >= end {
                bail!("超时，没有等到 {:?}", any);
            }
            self.read_some(end - now).await?;
        }
    }

    /// 执行一条命令（必须来自 cmds 模块），返回哨兵之间的输出。
    pub async fn run(&mut self, cmd: &str, secs: u64) -> Result<Output> {
        use std::io::Write as _;
        self.seq += 1;
        let (sb, se) = (format!("__S{}B__", self.seq), format!("__E{}E__", self.seq));
        self.buf.clear();
        let t0 = Instant::now();
        self.out.clear();
        let _ = write!(self.out, "echo __S{}'B'__;{};echo __E{}'E'__\r\n", self.seq, cmd, self.seq);
        self.s.write_all(&self.out).await?;
        let end = t0 + Duration::from_secs(secs);
        let mut scan_from = 0;
        let stop = loop {
            if let Some(i) = find(&self.buf[scan_from..], se.as_bytes()) {
                break scan_from + i;
            }
            let now = Instant::now();
            if now >= end {
                bail!("命令超时: {cmd}");
            }
            scan_from = self.buf.len().saturating_sub(se.len() - 1);
            self.read_some(end - now).await?;
        };
        // 与原实现相同：第一个起始哨兵到最后一个结束哨兵之间是正文（输出里碰巧含哨兵文字时取法不变）。
        // 只把两者之间的正文转成文本，不再整块复制三遍。
        let stop = rfind(&self.buf[stop..], se.as_bytes()).map_or(stop, |i| stop + i);
        let mut start = find(&self.buf[..stop], sb.as_bytes()).map(|i| i + sb.len()).context("缺少起始哨兵")?;
        // 等同于先去掉全部 \r 再去掉开头的换行
        while start < stop && matches!(self.buf[start], b'\r' | b'\n') {
            start += 1;
        }
        let mut text = String::from_utf8_lossy(&self.buf[start..stop]).into_owned();
        text.retain(|c| c != '\r');
        let bytes = self.buf.len();
        self.buf.clear();
        Ok(Output { text, elapsed: t0.elapsed(), bytes })
    }
}

#[derive(Clone, Copy)]
enum Iac {
    Data,
    Command,
    Option(u8),
    Subnegotiation,
    SubnegotiationEnd,
}

impl Iac {
    fn decode(&mut self, mut input: &[u8], out: &mut Vec<u8>) -> Vec<u8> {
        let mut replies = Vec::new();
        while !input.is_empty() {
            if matches!(self, Self::Data) {
                let data = input.iter().position(|&b| b == 255).unwrap_or(input.len());
                out.extend_from_slice(&input[..data]);
                input = &input[data..];
                if input.is_empty() {
                    break;
                }
            }
            let (&b, rest) = input.split_first().unwrap();
            input = rest;
            *self = match (*self, b) {
                (Self::Data, _) => Self::Command,
                (Self::Command, 250) => Self::Subnegotiation,
                (Self::Command, 251..=254) => Self::Option(b),
                (Self::Command, 255) => {
                    out.push(b);
                    Self::Data
                }
                (Self::Command, _) => Self::Data,
                (Self::Option(cmd), _) => {
                    match cmd {
                        253 => replies.extend_from_slice(&[255, 252, b]), // DO → WONT
                        251 => replies.extend_from_slice(&[255, 254, b]), // WILL → DONT
                        _ => {}
                    }
                    Self::Data
                }
                (Self::Subnegotiation, 255) => Self::SubnegotiationEnd,
                (Self::SubnegotiationEnd, 240) => Self::Data,
                (Self::Subnegotiation | Self::SubnegotiationEnd, _) => Self::Subnegotiation,
            };
        }
        replies
    }
}

fn find(h: &[u8], n: &[u8]) -> Option<usize> {
    h.windows(n.len()).position(|w| w == n)
}

fn rfind(h: &[u8], n: &[u8]) -> Option<usize> {
    h.windows(n.len()).rposition(|w| w == n)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 本机回环（127.0.0.1:0，只连测试自己建的端点）：命令连同回车一次写出；正文与旧实现一致；
    /// 哨兵被拆在两次读里也能认出。
    #[tokio::test]
    async fn run_sends_one_write_and_extracts_body() {
        use tokio::net::TcpListener;
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut c, _) = l.accept().await.unwrap();
            let mut got = Vec::new();
            let mut b = [0u8; 256];
            while !got.ends_with(b"\r\n") {
                let n = c.read(&mut b).await.unwrap();
                got.extend_from_slice(&b[..n]);
            }
            // 回显（带引号，不构成哨兵）+ 输出，结束哨兵拆成两段发
            c.write_all(b"echo __S1'B'__;cat x;echo __E1'E'__\r\n__S1B__\r\n\r\nline1\r\nline2\r\n__E1").await.unwrap();
            tokio::time::sleep(Duration::from_millis(30)).await;
            c.write_all(b"E__\r\n# ").await.unwrap();
            got
        });
        let s = TcpStream::connect(addr).await.unwrap();
        let mut sess = Session { s, buf: Vec::new(), tmp: vec![0; 16384].into_boxed_slice(), out: Vec::new(), seq: 0, iac: Iac::Data };
        let o = sess.run("cat x", 5).await.unwrap();
        assert_eq!(o.text, "line1\nline2\n");
        assert_eq!(server.await.unwrap(), b"echo __S1'B'__;cat x;echo __E1'E'__\r\n");
    }

    #[test]
    fn iac_handles_every_split_point() {
        let data = [b'A', 255, 253, 1, 255, 251, 2, 255, 250, 3, 255, 255, 240, 255, 240, 255, 255, b'B'];
        for n in 0..=data.len() {
            let mut iac = Iac::Data;
            let mut out = Vec::new();
            let mut replies = iac.decode(&data[..n], &mut out);
            replies.extend(iac.decode(&data[n..], &mut out));
            assert_eq!(out, [b'A', 255, b'B']);
            assert_eq!(replies, [255, 252, 1, 255, 254, 2]);
        }
    }
}
