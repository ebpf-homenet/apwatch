//! 内存时间序列 + 低频追加落盘。
//!
//! 只存前端显示需要的精度（SPEC“数据与存储”）：
//! 档 0 原始样本留 6 小时，档 1 两分钟桶留 24 小时，档 2 十五分钟桶留 7 天，档 3 一小时桶留 30 天。
//! 每档直接由原始样本聚合。新数据只在内存各档序列里，按保存间隔（默认 6 小时）把各档末尾还没写过的行
//! 追加写盘，退出时再写一次（被挤出保留期前还没写的行先转进待写区）：
//! `tN-YYYY-MM-DD.jsonl.gz` 存各档、`ev-YYYY-MM-DD.jsonl.gz` 存事件，每次追加是一个新的 gzip 成员，不重写旧内容。

use flate2::bufread::GzDecoder;
use flate2::write::GzEncoder;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::io::{BufRead, BufReader, Read, Seek, Write};
use std::path::{Path, PathBuf};

pub struct Tier {
    /// 桶宽（秒）；0 表示原始样本
    pub step: i64,
    pub keep: i64,
}

pub const TIERS: [Tier; 4] = [
    Tier { step: 0, keep: 6 * 3600 },
    Tier { step: 120, keep: 86400 },
    Tier { step: 900, keep: 7 * 86400 },
    Tier { step: 3600, keep: 30 * 86400 },
];
pub const EVENT_KEEP: i64 = 30 * 86400;
pub const EVENT_CAP: usize = 20_000;

/// 页面时间范围对应的档。
pub fn tier_for(span: i64) -> usize {
    TIERS.iter().position(|t| span <= t.keep).unwrap_or(TIERS.len() - 1)
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Agg {
    Mean,
    Min,
    Max,
    Last,
    Sum,
}

pub struct Schema {
    pub names: &'static [&'static str],
    pub aggs: &'static [Agg],
}

use Agg::*;
pub const RADIO: Schema = Schema {
    // busy_max 追加在末尾：长周期视图里保留短时尖峰
    names: &[
        "busy", "tx", "rx", "other", "self", "obss", "nf", "clients", "tx_mbps", "rx_mbps", "phy_err_ps", "tx_fail",
        "width", "chan", "busy_max",
    ],
    aggs: &[Mean, Mean, Mean, Mean, Mean, Mean, Mean, Mean, Mean, Mean, Mean, Sum, Min, Last, Max],
};
pub const VAP: Schema = Schema {
    // tx_pkts / retries 追加在末尾：旧记录少这两列，回放时补 NaN
    names: &["retry_pct", "auth_att", "auth_ok", "beacon_fail", "probe_drop", "tx_fail", "temp", "therm_level", "tx_pkts", "retries"],
    aggs: &[Mean, Sum, Sum, Sum, Sum, Sum, Max, Max, Sum, Sum],
};
pub const AP: Schema = Schema { names: &["cpu", "mem_pct", "load"], aggs: &[Mean, Mean, Mean] };
pub const CLIENT: Schema = Schema {
    names: &["rssi", "rssi_min", "tx", "rx", "idle", "band"],
    aggs: &[Mean, Min, Mean, Mean, Mean, Last],
};

pub fn schema(key: &str) -> &'static Schema {
    if key.starts_with("radio") {
        &RADIO
    } else if key.starts_with("vap") {
        &VAP
    } else if key == "ap" {
        &AP
    } else {
        &CLIENT
    }
}

fn combine(mode: Agg, acc: f64, n: u32, x: f64) -> f64 {
    if x.is_nan() {
        return acc;
    }
    if acc.is_nan() {
        return x;
    }
    match mode {
        Mean => acc + (x - acc) / (n as f64 + 1.0),
        Min => acc.min(x),
        Max => acc.max(x),
        Last => x,
        Sum => acc + x,
    }
}

/// 查询结果：时刻与数值各一块连续存放（每行 w 列），不再每行一次小分配。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct View {
    pub t: Vec<i64>,
    pub v: Vec<f32>,
    pub w: usize,
}

impl View {
    fn with_capacity(rows: usize, w: usize) -> Self {
        View { t: Vec::with_capacity(rows), v: Vec::with_capacity(rows * w), w }
    }
    pub fn len(&self) -> usize {
        self.t.len()
    }
    #[allow(dead_code)]
    pub fn is_empty(&self) -> bool {
        self.t.is_empty()
    }
    /// 第 i 行
    pub fn row(&self, i: usize) -> &[f32] {
        &self.v[i * self.w..(i + 1) * self.w]
    }
    /// 追加一行，列数按 w 截断或补 NaN（与 Rows::push_back 相同）。
    fn push(&mut self, t: i64, v: impl IntoIterator<Item = f32>) {
        self.t.push(t);
        let before = self.v.len();
        self.v.extend(v.into_iter().take(self.w));
        self.v.resize(before + self.w, f32::NAN);
    }
    #[cfg(test)]
    pub fn from_rows(rows: &[(i64, Vec<f32>)]) -> Self {
        let w = rows.first().map_or(0, |r| r.1.len());
        let mut out = View::with_capacity(rows.len(), w);
        for (t, v) in rows {
            out.push(*t, v.iter().copied());
        }
        out
    }
}

/// 按固定宽度的时间桶合并样本。Mean 用逐个均值递推，NaN 视为缺失。
pub fn bucketize(rows: &View, step: i64, aggs: &[Agg]) -> View {
    let w = rows.w;
    let mut out = View::with_capacity(rows.len().min(64), w);
    let mut acc: Vec<f64> = vec![0.0; w];
    let mut n: Vec<u32> = vec![0; w];
    let mut cur: Option<i64> = None;
    for i in 0..rows.len() {
        let (t, v) = (rows.t[i], rows.row(i));
        let b = t - t.rem_euclid(step);
        if cur == Some(b) {
            for j in 0..w {
                let x = v[j] as f64;
                acc[j] = combine(aggs[j], acc[j], n[j], x);
                if !x.is_nan() {
                    n[j] += 1;
                }
            }
        } else {
            if let Some(cb) = cur {
                out.push(cb, acc.iter().map(|x| *x as f32));
            }
            for j in 0..w {
                acc[j] = v[j] as f64;
                n[j] = u32::from(!v[j].is_nan());
            }
            cur = Some(b);
        }
    }
    if let Some(cb) = cur {
        out.push(cb, acc.iter().map(|x| *x as f32));
    }
    out
}

/// 一档的数据：时刻与数值分别连续存放，一行 = 一个时刻 + 固定列数的值。
///
/// 原先每行是 `(i64, Vec<f32>)`，每个样本一次小分配，分配器开销比数据本身还大；容器按倍数
/// 扩容，滑动窗口稳定后常空着近一半。现在按 1/8 增长，容量贴近实际行数。
#[derive(Default)]
pub struct Rows {
    t: VecDeque<i64>,
    v: VecDeque<f32>,
    /// 列数：首行定下。同一序列各行列数相同（采集端按 schema 生成，读盘时 dec 补齐）。
    w: usize,
    /// 相邻两行时刻倒序的处数。正常按时刻追加为 0，查询可二分；本机时钟回拨后大于 0，
    /// 查询退回逐行过滤，直到倒序的行过期移出。每次增删只多一次比较。
    inversions: usize,
}

fn reserve_step<T>(d: &mut VecDeque<T>, n: usize) {
    if d.len() + n > d.capacity() {
        d.reserve_exact((d.len() / 8).max(n).max(16));
    }
}

impl Rows {
    pub fn len(&self) -> usize {
        self.t.len()
    }
    #[allow(dead_code)]
    pub fn is_empty(&self) -> bool {
        self.t.is_empty()
    }
    fn push_back(&mut self, t: i64, v: &[f32]) {
        if self.t.is_empty() {
            self.w = v.len();
            self.v.clear();
            self.inversions = 0;
        } else if self.t.back().is_some_and(|&b| t < b) {
            self.inversions += 1;
        }
        reserve_step(&mut self.t, 1);
        reserve_step(&mut self.v, self.w);
        self.t.push_back(t);
        let n = v.len().min(self.w);
        self.v.extend(v[..n].iter().copied());
        self.v.extend(std::iter::repeat_n(f32::NAN, self.w - n));
    }
    fn pop_front(&mut self) {
        if self.t.len() >= 2 && self.t[1] < self.t[0] {
            self.inversions -= 1;
        }
        if self.t.pop_front().is_some() {
            self.v.drain(..self.w);
        }
    }
    pub fn t(&self, i: usize) -> i64 {
        self.t[i]
    }
    /// [from, to] 内的行号范围。有序时二分；有倒序时给全部行并要求调用方逐行判断（第三项为 true）。
    fn span(&self, from: i64, to: i64) -> (usize, usize, bool) {
        if self.inversions == 0 {
            (self.t.partition_point(|&x| x < from), self.t.partition_point(|&x| x <= to), false)
        } else {
            (0, self.t.len(), true)
        }
    }
    pub fn front_t(&self) -> Option<i64> {
        self.t.front().copied()
    }
    pub fn back_t(&self) -> Option<i64> {
        self.t.back().copied()
    }
    /// 第 i 行的第 field 列；列不存在时 None。
    pub fn get(&self, i: usize, field: usize) -> Option<f32> {
        (field < self.w).then(|| self.v[i * self.w + field])
    }
    /// 第 i 行（复制出来）。
    pub fn row(&self, i: usize) -> (i64, Vec<f32>) {
        (self.t[i], self.v.range(i * self.w..(i + 1) * self.w).copied().collect())
    }
    fn row_iter(&self, i: usize) -> impl Iterator<Item = f32> + '_ {
        self.v.range(i * self.w..(i + 1) * self.w).copied()
    }
}

/// 尚未关闭的桶：逐样本递推，结果与对桶内原始样本做 bucketize 逐位相同。
/// 原先把桶内原始样本各复制一份存着（1 小时档每序列 120 份），关闭或查询时再 bucketize。
struct Open {
    b: i64,
    acc: Vec<f64>,
    n: Vec<u32>,
}

impl Open {
    fn start(b: i64, v: &[f32]) -> Self {
        Open { b, acc: v.iter().map(|x| *x as f64).collect(), n: v.iter().map(|x| u32::from(!x.is_nan())).collect() }
    }
    fn add(&mut self, v: &[f32], aggs: &[Agg]) {
        for i in 0..self.acc.len().min(v.len()) {
            let x = v[i] as f64;
            self.acc[i] = combine(aggs[i], self.acc[i], self.n[i], x);
            if !x.is_nan() {
                self.n[i] += 1;
            }
        }
    }
    fn value(&self) -> Vec<f32> {
        self.acc.iter().map(|x| *x as f32).collect()
    }
}

#[derive(Default)]
pub struct Series {
    /// 各档已有的数据：档 0 是原始样本，其余是已关闭的桶
    pub rows: [Rows; 4],
    /// 档 1～3 正在累积、尚未关闭的桶
    open: [Option<Open>; 4],
    /// 各档末尾还没写盘的行数。写盘直接从 rows 取，不另存一份待写文本。
    unflushed: [usize; 4],
}

/// 超出保留期被挤掉、却还没写盘的行（档, 时刻, 值），要先存进待写区。
type Spilled = Vec<(usize, i64, Vec<f32>)>;

impl Series {
    /// feed[i]=false 表示该档这一桶已经在文件里（回放时用）。
    fn push(&mut self, t: i64, v: &[f32], now: i64, aggs: &[Agg], feed: [bool; 4]) -> Spilled {
        for (i, tier) in TIERS.iter().enumerate().skip(1) {
            if !feed[i] {
                continue;
            }
            let b = t - t.rem_euclid(tier.step);
            match &mut self.open[i] {
                Some(o) if o.b == b => o.add(v, aggs),
                slot => {
                    if let Some(o) = slot.take() {
                        self.rows[i].push_back(o.b, &o.value());
                        self.unflushed[i] += 1;
                    }
                    *slot = Some(Open::start(b, v));
                }
            }
        }
        if feed[0] && t >= now - TIERS[0].keep {
            self.rows[0].push_back(t, v);
            self.unflushed[0] += 1;
        }
        self.prune(now)
    }

    fn close_elapsed(&mut self, through: i64) {
        for (i, open) in self.open.iter_mut().enumerate().skip(1) {
            if open.as_ref().is_some_and(|o| o.b + TIERS[i].step <= through) {
                let o = open.take().unwrap();
                self.rows[i].push_back(o.b, &o.value());
                self.unflushed[i] += 1;
            }
        }
    }

    fn prune(&mut self, now: i64) -> Spilled {
        let mut spilled = Vec::new();
        for (i, tier) in TIERS.iter().enumerate() {
            while self.rows[i].front_t().is_some_and(|x| x < now - tier.keep) {
                if self.unflushed[i] >= self.rows[i].len() {
                    let (rt, rv) = self.rows[i].row(0);
                    spilled.push((i, rt, rv));
                    self.unflushed[i] -= 1;
                }
                self.rows[i].pop_front();
            }
        }
        spilled
    }

    /// 最近 secs 秒的原始样本某一列（健康规则、小图用）。各档按时刻追加，二分找起点，不从头扫。
    pub fn recent(&self, field: usize, secs: i64, now: i64) -> Vec<f32> {
        let r = &self.rows[0];
        let (lo, hi, check) = r.span(now - secs, i64::MAX);
        (lo..hi).filter(|&i| !check || r.t(i) >= now - secs).filter_map(|i| r.get(i, field)).collect()
    }

    /// 取 [from, to] 的数据：按跨度选档，必要时再降采样到不超过 max_points 个点。
    pub fn query(&self, from: i64, to: i64, max_points: usize, aggs: &[Agg]) -> View {
        let ti = tier_for(to - from);
        let r = &self.rows[ti];
        let (lo, hi, check) = r.span(from, to);
        // 当前未满的桶也算进去，图的右端才不会缺一段
        let open = self.open[ti].as_ref().filter(|o| ti > 0 && o.b >= from && o.b <= to);
        let w = if !r.is_empty() { r.w } else { open.map_or(0, |o| o.acc.len()) };
        let mut rows = View::with_capacity(hi - lo + usize::from(open.is_some()), w);
        for i in lo..hi {
            let t = r.t(i);
            if !check || (t >= from && t <= to) {
                rows.push(t, r.row_iter(i));
            }
        }
        if let Some(o) = open {
            rows.push(o.b, o.acc.iter().map(|x| *x as f32));
        }
        if rows.len() > max_points && max_points > 0 {
            let step = ((to - from) / max_points as i64).max(1);
            rows = bucketize(&rows, step, aggs);
        }
        rows
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Event {
    pub t: i64,
    /// assoc / online / offline / roam / radar / dfs / precac / radio_restart / chan / width / ap_reboot / collector / gap / control
    pub kind: String,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub band: Option<u8>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub mac: Option<String>,
    pub msg: String,
    /// 来自内核日志时的 AP 开机后秒数
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub kts: Option<f64>,
}

/// 旧明文文件混存原始样本和事件。压缩日文件按类型直接解码。
#[derive(Deserialize)]
#[serde(untagged)]
enum Rec {
    S(SIn),
    E(EventIn),
}

#[derive(Deserialize)]
struct SIn {
    s: String,
    t: i64,
    v: Vec<Option<f32>>,
}

#[derive(Deserialize)]
struct BIn {
    k: usize,
    a: String,
    t: i64,
    v: Vec<Option<f32>>,
}

#[derive(Deserialize)]
struct EventIn {
    e: Event,
}

#[derive(Serialize)]
struct EventOut<'a> {
    e: &'a Event,
}

fn enc(v: &[f32]) -> Vec<Option<f32>> {
    v.iter().map(|x| (!x.is_nan()).then_some(*x)).collect()
}

/// 写盘用的行，字段和顺序与旧版相同，键借用、不复制。
#[derive(Serialize)]
struct SOut<'a> {
    s: &'a str,
    t: i64,
    v: Vec<Option<f32>>,
}
#[derive(Serialize)]
struct BOut<'a> {
    k: usize,
    a: &'a str,
    t: i64,
    v: Vec<Option<f32>>,
}

/// 一行写盘文本（不含换行）。
fn line(tier: usize, key: &str, t: i64, v: Vec<Option<f32>>) -> serde_json::Result<String> {
    if tier == 0 {
        serde_json::to_string(&SOut { s: key, t, v })
    } else {
        serde_json::to_string(&BOut { k: tier, a: key, t, v })
    }
}

fn dec(key: &str, v: Vec<Option<f32>>) -> Vec<f32> {
    let mut v: Vec<f32> = v.into_iter().map(|x| x.unwrap_or(f32::NAN)).collect();
    v.resize(schema(key).names.len(), f32::NAN);
    v
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct Name {
    pub name: String,
    pub ip: String,
}

/// 设备名册的一项：首次 / 最近一次在 AP 上见到的时刻，以及最近的频段。
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct Seen {
    pub first: i64,
    pub last: i64,
    pub band: u8,
}

#[derive(Default, Serialize, Deserialize)]
struct NameFile {
    /// 2026-10-27 前经 lanwatch 拿到的主机名；只读入、并进 dhcp，不再写出
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    lan: BTreeMap<String, Name>,
    #[serde(default)]
    dhcp: BTreeMap<String, Name>,
    #[serde(default)]
    seen: BTreeMap<String, Seen>,
}

/// 设备显示名的解析结果：备注 > DHCP 主机名。IP 取租约，没有租约（静态 IP）时取 ARP 表。
#[derive(Clone, Debug, Default, Serialize, PartialEq)]
pub struct Resolved {
    pub name: Option<String>,
    /// alias / dhcp / 空
    pub name_src: &'static str,
    /// 设备自己广播的名字（DHCP 主机名），供“恢复默认”参考
    pub hostname: Option<String>,
    pub alias: Option<String>,
    pub ip: Option<String>,
}

pub struct Store {
    pub series: HashMap<String, Series>,
    pub events: VecDeque<Event>,
    pub dhcp: BTreeMap<String, Name>,
    /// 本机 ARP 表 MAC → IP，只在内存里，每轮慢速采集刷新
    pub arp: BTreeMap<String, String>,
    pub aliases: BTreeMap<String, String>,
    /// 设备名册：连过 AP 的终端，不随实时列表的 24 小时窗口过期
    pub seen: BTreeMap<String, Seen>,
    /// 待写区：被挤出保留期前没来得及写盘的行（少见），每行以换行结尾
    pending: [String; 4],
    pending_ev: String,
    dir: Option<PathBuf>,
    names_dirty: bool,
    /// 内核日志去重游标：(AP 开机时刻, 已处理到的最大时间戳)
    kstate: Option<(i64, f64)>,
    kstate_dirty: bool,
    /// 一轮采集开始的时刻。命令执行中不能关闭它还可能写入的桶。
    pub sample_started: Option<i64>,
}

pub fn atomic_write(dir: &Path, name: &str, data: &[u8]) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    let parent = std::fs::File::open(dir)?;
    let tmp = dir.join(format!("{name}.tmp"));
    let mut f = std::fs::File::create(&tmp)?;
    f.write_all(data)?;
    f.sync_all()?;
    std::fs::rename(&tmp, dir.join(name))?;
    parent.sync_all()
}

/// 追加一个 gzip 成员：`write` 往里写若干行。
fn append_gz(path: &Path, write: impl FnOnce(&mut dyn Write) -> std::io::Result<()>) -> std::io::Result<()> {
    let f = std::fs::OpenOptions::new().create(true).append(true).open(path)?;
    let len = f.metadata()?.len();
    let result = (|| {
        let mut g = GzEncoder::new(std::io::BufWriter::new(&f), flate2::Compression::default());
        write(&mut g)?;
        g.finish()?.into_inner().map_err(|e| e.into_error())?.sync_all()
    })();
    if result.is_err() {
        // 编码器及其缓冲已释放。保留内存中的整批数据，下次从原长度重试。
        if let Err(e) = f.set_len(len).and_then(|()| f.sync_all()) {
            tracing::warn!(?path, "撤回未完成的写盘失败：{e}");
        }
    }
    result
}

fn visit_lines(r: &mut impl BufRead, complete_only: bool, visit: &mut impl FnMut(&str)) -> std::io::Result<()> {
    let mut line = Vec::new();
    while r.read_until(b'\n', &mut line)? > 0 {
        if !complete_only || line.ends_with(b"\n") {
            if let Ok(s) = std::str::from_utf8(&line) {
                visit(s.trim_end_matches(['\r', '\n']));
            }
        }
        line.clear();
    }
    Ok(())
}

/// 从原成员之后找下一个 gzip 头。解码错误时可能已经读过真正的边界，因而要回退再找。
fn seek_gzip(r: &mut BufReader<std::fs::File>) -> std::io::Result<bool> {
    loop {
        let buf = r.fill_buf()?;
        if buf.is_empty() {
            return Ok(false);
        }
        if let Some(i) = buf.iter().position(|&x| x == 0x1f) {
            r.consume(i);
            let mut header = [0; 10];
            match r.read_exact(&mut header) {
                Ok(()) => {
                    // 本程序各版本都由 GzEncoder 写无可选字段、无 mtime 的成员。
                    let found = header[..8] == [0x1f, 0x8b, 8, 0, 0, 0, 0, 0];
                    r.seek_relative(if found { -10 } else { -9 })?;
                    if found {
                        return Ok(true);
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(false),
                Err(e) => return Err(e),
            }
        } else {
            let len = buf.len();
            r.consume(len);
        }
    }
}

fn read_lines(path: &Path, mut visit: impl FnMut(&str)) -> std::io::Result<()> {
    let mut r = BufReader::new(std::fs::File::open(path)?);
    if path.extension().is_none_or(|x| x != "gz") {
        return visit_lines(&mut r, false, &mut visit);
    }
    while !r.fill_buf()?.is_empty() {
        let start = r.stream_position()?;
        let mut member = BufReader::new(GzDecoder::new(&mut r));
        if let Err(e) = visit_lines(&mut member, true, &mut visit) {
            tracing::warn!(?path, start, "读取压缩成员失败，尝试读取后续成员：{e}");
            r.seek(std::io::SeekFrom::Start(start + 1))?;
            if !seek_gzip(&mut r)? {
                break;
            }
        }
    }
    Ok(())
}

fn replay_lines(path: &Path, visit: impl FnMut(&str)) {
    if let Err(e) = read_lines(path, visit) {
        tracing::warn!(?path, "读取历史文件失败：{e}");
    }
}

fn list(dir: &Path, f: impl Fn(&str) -> bool) -> Vec<PathBuf> {
    let mut v: Vec<PathBuf> = std::fs::read_dir(dir)
        .map(|rd| rd.flatten().filter(|e| f(&e.file_name().to_string_lossy())).map(|e| e.path()).collect())
        .unwrap_or_default();
    v.sort();
    v
}

/// 2026-10-26 版本的明文日文件：YYYY-MM-DD.jsonl
fn is_legacy(n: &str) -> bool {
    n.len() == 16 && n.ends_with(".jsonl") && n.as_bytes()[4] == b'-'
}

fn file_prefix(i: usize) -> String {
    format!("t{i}-")
}

impl Store {
    pub fn new(dir: Option<PathBuf>) -> Self {
        Store {
            series: HashMap::new(),
            events: VecDeque::new(),
            dhcp: BTreeMap::new(),
            arp: BTreeMap::new(),
            aliases: BTreeMap::new(),
            seen: BTreeMap::new(),
            pending: Default::default(),
            pending_ev: String::new(),
            dir,
            names_dirty: false,
            kstate: None,
            kstate_dirty: false,
            sample_started: None,
        }
    }

    pub fn push(&mut self, key: &str, t: i64, v: &[f32], now: i64) {
        let s = schema(key);
        debug_assert_eq!(v.len(), s.names.len(), "{key}");
        let ser = match self.series.get_mut(key) {
            Some(x) => x,
            None => self.series.entry(key.to_string()).or_default(),
        };
        let spilled = ser.push(t, v, now, s.aggs, [true; 4]);
        self.spill(key, spilled);
    }

    fn spill(&mut self, key: &str, rows: Spilled) {
        if self.dir.is_none() {
            return;
        }
        for (k, t, v) in rows {
            if let Ok(l) = line(k, key, t, enc(&v)) {
                self.pending[k].push_str(&l);
                self.pending[k].push('\n');
            }
        }
    }

    pub fn recent(&self, key: &str, field: usize, secs: i64, now: i64) -> Vec<f32> {
        self.series.get(key).map(|s| s.recent(field, secs, now)).unwrap_or_default()
    }

    pub fn event(&mut self, e: Event) {
        if self.dir.is_some() {
            if let Ok(l) = serde_json::to_string(&EventOut { e: &e }) {
                self.pending_ev.push_str(&l);
                self.pending_ev.push('\n');
            }
        }
        self.insert_event(e);
    }

    pub fn maintain(&mut self, now: i64) {
        let through = self.sample_started.map_or(now, |t| now.min(t));
        let mut pending = Vec::new();
        self.series.retain(|key, s| {
            s.close_elapsed(through);
            let spilled = s.prune(through);
            if !spilled.is_empty() {
                pending.push((key.clone(), spilled));
            }
            s.rows.iter().any(|r| !r.is_empty()) || s.open.iter().any(Option::is_some)
        });
        for (key, spilled) in pending {
            self.spill(&key, spilled);
        }
        while self.events.front().is_some_and(|e| e.t < now - EVENT_KEEP) {
            self.events.pop_front();
        }
    }

    fn insert_event(&mut self, e: Event) {
        // 内核日志补拉的事件可能早于已有事件，按时间插入
        let pos = self.events.iter().rposition(|x| x.t <= e.t).map(|i| i + 1).unwrap_or(0);
        self.events.insert(pos, e);
        while self.events.len() > EVENT_CAP {
            self.events.pop_front();
        }
    }

    pub fn set_arp(&mut self, list: Vec<(String, String)>) {
        self.arp = list.into_iter().collect();
    }

    pub fn set_dhcp(&mut self, mac: &str, n: Name) {
        if self.dhcp.get(mac) != Some(&n) {
            self.dhcp.insert(mac.to_string(), n);
            self.names_dirty = true;
        }
    }

    pub fn touch_seen(&mut self, mac: &str, band: u8, t: i64) {
        // 每台在线终端每轮一次：已登记的不再为键分配
        match self.seen.get_mut(mac) {
            Some(e) => {
                e.last = e.last.max(t);
                e.band = band;
            }
            None => {
                self.seen.insert(mac.to_string(), Seen { first: t, last: t, band });
            }
        }
        self.names_dirty = true;
    }

    /// 名册里的全部设备：在 AP 上见过的，加上只登记了备注的。
    pub fn known_macs(&self) -> Vec<String> {
        let mut v: Vec<String> = self.seen.keys().chain(self.aliases.keys()).cloned().collect();
        v.sort();
        v.dedup();
        v
    }

    /// 名册是 2026-10-27 加的：之前的设备从已有的终端序列补出首次 / 最近时刻。
    fn seed_seen(&mut self) {
        for (k, s) in &self.series {
            let Some(mac) = k.strip_prefix("c:") else { continue };
            if self.seen.contains_key(mac) {
                continue;
            }
            let first = s.rows.iter().filter_map(|r| r.front_t()).min();
            // 各档最后一行里时刻最大的那个（同为最大取后一档，与 max_by_key 一致）
            let mut last: Option<(i64, &Rows)> = None;
            for r in &s.rows {
                if let Some(t) = r.back_t() {
                    if last.is_none_or(|(lt, _)| t >= lt) {
                        last = Some((t, r));
                    }
                }
            }
            if let (Some(first), Some((lt, r))) = (first, last) {
                let band = r.get(r.len() - 1, 5).filter(|b| b.is_finite()).unwrap_or(0.0) as u8;
                self.seen.insert(mac.to_string(), Seen { first, last: lt, band });
                self.names_dirty = true;
            }
        }
    }

    /// 2026-10-27 去掉 lanwatch 来源：它的名字本来就取自 DHCP 租约，并进 DHCP 记录，已有的 DHCP 记录优先。
    fn merge_lan(&mut self, lan: BTreeMap<String, Name>) {
        for (mac, n) in lan {
            let e = self.dhcp.entry(mac).or_default();
            if e.name.is_empty() {
                e.name = n.name;
            }
            if e.ip.is_empty() {
                e.ip = n.ip;
            }
        }
        self.dhcp.retain(|_, n| !n.name.is_empty() || !n.ip.is_empty());
        self.names_dirty = true;
    }

    /// 设置或清除自定义名。用户操作，立即写盘。
    pub fn set_alias(&mut self, mac: &str, name: Option<String>) -> std::io::Result<()> {
        let mut aliases = self.aliases.clone();
        match name.map(|s| s.trim().to_string()).filter(|s| !s.is_empty()) {
            Some(n) => aliases.insert(mac.to_string(), n),
            None => aliases.remove(mac),
        };
        if let Some(dir) = &self.dir {
            if let Err(e) = atomic_write(dir, "aliases.json", &serde_json::to_vec_pretty(&aliases)?) {
                // rename 可能已经成功，只是目录同步失败。按实际文件更新内存，并向调用方报告持久化失败。
                if let Some(on_disk) = std::fs::read(dir.join("aliases.json")).ok()
                    .and_then(|data| serde_json::from_slice(&data).ok())
                {
                    self.aliases = on_disk;
                }
                return Err(e);
            }
        }
        self.aliases = aliases;
        Ok(())
    }

    /// 只要显示名时用：与 resolve(mac).name 相同，但借用、不复制。
    pub fn name(&self, mac: &str) -> Option<&str> {
        self.aliases.get(mac).map(String::as_str).or_else(|| self.dhcp.get(mac).map(|n| n.name.as_str()).filter(|n| !n.is_empty()))
    }

    /// 与 resolve(mac).ip 相同，借用。
    pub fn ip(&self, mac: &str) -> Option<&str> {
        self.dhcp.get(mac).map(|n| n.ip.as_str()).filter(|x| !x.is_empty()).or_else(|| self.arp.get(mac).map(String::as_str))
    }

    pub fn resolve(&self, mac: &str) -> Resolved {
        let alias = self.aliases.get(mac).cloned();
        let hostname = self.dhcp.get(mac).filter(|n| !n.name.is_empty()).map(|n| n.name.clone());
        let (name, name_src) = match (&alias, &hostname) {
            (Some(a), _) => (Some(a.clone()), "alias"),
            (None, Some(h)) => (Some(h.clone()), "dhcp"),
            _ => (None, ""),
        };
        let ip = self
            .dhcp
            .get(mac)
            .map(|n| n.ip.clone())
            .filter(|x| !x.is_empty())
            .or_else(|| self.arp.get(mac).cloned());
        Resolved { name, name_src, hostname, alias, ip }
    }

    /// 内核事件去重用：同一次开机内已处理到的最大时间戳；AP 重启过则从 0 开始。
    pub fn max_kts(&self, boot: i64) -> f64 {
        match self.kstate {
            Some((b, k)) if b.abs_diff(boot) < 120 => k,
            _ => 0.0,
        }
    }

    pub fn set_kts(&mut self, boot: i64, k: f64) {
        self.kstate = Some((boot, k));
        self.kstate_dirty = true;
    }

    pub fn reset_kts(&mut self) {
        self.kstate = None;
        self.kstate_dirty = true;
    }

    /// 把还没写盘的行追加写到当天的压缩文件（每档一个 gzip 成员）。返回写入的行数。
    pub fn flush(&mut self, now: i64) -> std::io::Result<usize> {
        let Some(dir) = self.dir.clone() else {
            self.pending.iter_mut().for_each(String::clear);
            self.pending_ev.clear();
            self.series.values_mut().for_each(|s| s.unflushed = [0; 4]);
            return Ok(0);
        };
        std::fs::create_dir_all(&dir)?;
        let day = ymd(now);
        let mut n = 0;
        for i in 0..TIERS.len() {
            n += self.flush_tier(&dir, &day, i)?;
        }
        if !self.pending_ev.is_empty() {
            let text = std::mem::take(&mut self.pending_ev);
            if let Err(e) = append_gz(&dir.join(format!("ev-{day}.jsonl.gz")), |w| w.write_all(text.as_bytes())) {
                self.pending_ev = text;
                return Err(e);
            }
            n += text.lines().count();
        }
        if self.names_dirty {
            let nf = NameFile { lan: BTreeMap::new(), dhcp: self.dhcp.clone(), seen: self.seen.clone() };
            atomic_write(&dir, "names.json", &serde_json::to_vec(&nf).unwrap_or_default())?;
            self.names_dirty = false;
        }
        if self.kstate_dirty {
            atomic_write(&dir, "kstate.json", &serde_json::to_vec(&self.kstate)?)?;
            self.kstate_dirty = false;
        }
        Ok(n)
    }

    /// 某一档：先写待写区（被挤出保留期的行，更早），再写各序列末尾没写过的行。成功后才清计数。
    fn flush_tier(&mut self, dir: &Path, day: &str, i: usize) -> std::io::Result<usize> {
        if self.pending[i].is_empty() && self.series.values().all(|s| s.unflushed[i] == 0) {
            return Ok(0);
        }
        let mut n = self.pending[i].lines().count();
        let (pending, series) = (&self.pending[i], &self.series);
        append_gz(&dir.join(format!("{}{day}.jsonl.gz", file_prefix(i))), |w| {
            w.write_all(pending.as_bytes())?;
            for (key, s) in series {
                let r = &s.rows[i];
                for j in r.len() - s.unflushed[i]..r.len() {
                    let v = r.row_iter(j).map(|x| (!x.is_nan()).then_some(x)).collect();
                    let l = line(i, key, r.t(j), v).map_err(std::io::Error::other)?;
                    w.write_all(l.as_bytes())?;
                    w.write_all(b"\n")?;
                    n += 1;
                }
            }
            Ok(())
        })?;
        self.pending[i].clear();
        self.series.values_mut().for_each(|s| s.unflushed[i] = 0);
        Ok(n)
    }

    /// 删除超过各档保留期的文件（按文件日期，多留一天）。
    pub fn prune_files(&self, now: i64) {
        let Some(dir) = &self.dir else { return };
        let mut cut: Vec<(String, String)> =
            TIERS.iter().enumerate().map(|(i, t)| (file_prefix(i), ymd(now - t.keep - 86400))).collect();
        cut.push(("ev-".into(), ymd(now - EVENT_KEEP - 86400)));
        for p in list(dir, |n| n.ends_with(".jsonl.gz")) {
            let n = p.file_name().unwrap_or_default().to_string_lossy().to_string();
            for (pre, day) in &cut {
                if let Some(d) = n.strip_prefix(pre.as_str()) {
                    if d.len() >= 10 && d[..10] < *day.as_str() {
                        let _ = std::fs::remove_file(&p);
                    }
                }
            }
        }
    }

    /// 启动时回放历史文件；遇到旧版明文日文件先迁移成新格式。返回读到的记录数。
    pub fn load(&mut self, now: i64) -> usize {
        let n = self.load_files(now);
        self.seed_seen();
        n
    }

    fn load_files(&mut self, now: i64) -> usize {
        let Some(dir) = self.dir.clone() else { return 0 };
        if let Ok(b) = std::fs::read(dir.join("names.json")) {
            if let Ok(nf) = serde_json::from_slice::<NameFile>(&b) {
                self.dhcp = nf.dhcp;
                self.seen = nf.seen;
                if !nf.lan.is_empty() {
                    self.merge_lan(nf.lan);
                }
            }
            if self.dhcp.is_empty() {
                // 2026-10-26 版 names.json 直接是 lanwatch 的 mac→名字表
                if let Ok(m) = serde_json::from_slice::<BTreeMap<String, Name>>(&b) {
                    self.merge_lan(m);
                }
            }
        }
        if let Ok(b) = std::fs::read(dir.join("aliases.json")) {
            self.aliases = serde_json::from_slice(&b).unwrap_or_default();
        }
        if let Ok(b) = std::fs::read(dir.join("kstate.json")) {
            self.kstate = serde_json::from_slice(&b).ok();
        }
        let mut n = 0;

        // 1. 旧版明文日文件：完整回放（各档都重新聚合并进 pending），写成新格式后删除
        let legacy = list(&dir, is_legacy);
        if !legacy.is_empty() {
            for p in &legacy {
                replay_lines(p, |line| {
                    match serde_json::from_str::<Rec>(line) {
                        Ok(Rec::S(SIn { s, t, v })) if t >= now - TIERS[3].keep => {
                            let v = dec(&s, v);
                            self.push(&s, t, &v, now);
                            n += 1;
                        }
                        Ok(Rec::E(EventIn { e })) if e.t >= now - EVENT_KEEP => {
                            self.event(e);
                            n += 1;
                        }
                        _ => {}
                    }
                });
            }
            match self.flush(now) {
                Ok(_) => legacy.iter().for_each(|p| {
                    let _ = std::fs::remove_file(p);
                }),
                Err(e) => tracing::warn!("旧数据迁移写盘失败，保留旧文件：{e}"),
            }
            return n;
        }

        // 2. 事件
        for p in list(&dir, |x| x.starts_with("ev-") && x.ends_with(".jsonl.gz")) {
            replay_lines(&p, |line| {
                if let Ok(EventIn { e }) = serde_json::from_str(line) {
                    if e.t >= now - EVENT_KEEP {
                        self.insert_event(e);
                        n += 1;
                    }
                }
            });
        }
        // 3. 已关闭的桶
        #[allow(clippy::needless_range_loop)]
        for i in 1..TIERS.len() {
            for p in list(&dir, |x| x.starts_with(&file_prefix(i)) && x.ends_with(".jsonl.gz")) {
                replay_lines(&p, |line| {
                    if let Ok(BIn { k, a, t, v }) = serde_json::from_str(line) {
                        if k == i && t >= now - TIERS[i].keep {
                            let v = dec(&a, v);
                            self.series.entry(a).or_default().rows[i].push_back(t, &v);
                            n += 1;
                        }
                    }
                });
            }
        }
        // 4. 原始样本：恢复档 0，并重建各档未关闭的桶；已写盘的桶不重复喂。
        //    重建时关闭的桶上次没来得及写盘（异常退出），进 pending。
        let last: HashMap<String, [Option<i64>; 4]> = self
            .series
            .iter()
            .map(|(k, s)| (k.clone(), std::array::from_fn(|i| s.rows[i].back_t())))
            .collect();
        for p in list(&dir, |x| x.starts_with(&file_prefix(0)) && x.ends_with(".jsonl.gz")) {
            replay_lines(&p, |line| {
                if let Ok(SIn { s, t, v }) = serde_json::from_str(line) {
                    if t < now - TIERS[0].keep {
                        return;
                    }
                    let l = last.get(&s).copied().unwrap_or_default();
                    let feed: [bool; 4] =
                        std::array::from_fn(|i| i == 0 || l[i].is_none_or(|lt| t >= lt + TIERS[i].step));
                    let v = dec(&s, v);
                    let spilled = self.series.entry(s.clone()).or_default().push(t, &v, now, schema(&s).aggs, feed);
                    self.spill(&s, spilled);
                    n += 1;
                }
            });
        }
        // 原始样本本来就在文件里；重建时关闭的桶上次没写盘（异常退出），保留计数等下次写
        self.series.values_mut().for_each(|s| s.unflushed[0] = 0);
        n
    }
}

pub fn now() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0)
}

/// UTC+8 的日期，用作日文件名。
pub fn ymd(t: i64) -> String {
    let days = (t + 8 * 3600).div_euclid(86400);
    // 公历换算（Howard Hinnant 的 civil_from_days）
    let z = days + 719468;
    let era = z.div_euclid(146097);
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    format!("{:04}-{:02}-{:02}", if m <= 2 { y + 1 } else { y }, m, d)
}

pub fn wall_time(t: i64) -> String {
    let secs = (t + 8 * 3600).rem_euclid(86400);
    format!("{} {:02}:{:02}:{:02}", ymd(t), secs / 3600, secs / 60 % 60, secs % 60)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmpdir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("apwatch-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        d
    }

    #[test]
    fn date_names() {
        assert_eq!(ymd(1793008784), "2026-10-26");
        assert_eq!(ymd(0), "1970-01-01");
        assert_eq!(ymd(951782400 + 16 * 3600), "2000-03-01"); // 2000-02-29 16:00 UTC = 03-01 00:00 +8
    }

    #[test]
    fn recovers_members_after_every_truncation() {
        let dir = tmpdir("gzip-truncated");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("history.gz");
        let member = |text: &str| {
            let mut gz = GzEncoder::new(Vec::new(), flate2::Compression::default());
            gz.write_all(text.as_bytes()).unwrap();
            gz.finish().unwrap()
        };
        let before = member("before\n");
        let broken = member("partial member\n");
        let after = member("after\n");
        for n in 1..broken.len() {
            std::fs::write(&path, [&before[..], &broken[..n], &after[..]].concat()).unwrap();
            let mut lines = Vec::new();
            read_lines(&path, |line| lines.push(line.to_owned())).unwrap();
            assert_eq!(lines.first().map(String::as_str), Some("before"), "cut at {n}");
            assert_eq!(lines.last().map(String::as_str), Some("after"), "cut at {n}");
            assert_eq!(lines.iter().filter(|s| s.as_str() == "after").count(), 1);
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn append_failure_preserves_old_members_and_retries_without_duplicates() {
        let dir = tmpdir("gzip-rollback");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("history.gz");
        append_gz(&path, |w| w.write_all(b"old\n")).unwrap();
        let before = std::fs::read(&path).unwrap();
        assert!(append_gz(&path, |w| {
            w.write_all(b"retry\n")?;
            Err(std::io::Error::other("injected write failure"))
        }).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), before);
        append_gz(&path, |w| w.write_all(b"retry\n")).unwrap();
        let mut lines = Vec::new();
        read_lines(&path, |line| lines.push(line.to_owned())).unwrap();
        assert_eq!(lines, ["old", "retry"]);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn inactive_series_closes_only_elapsed_buckets_and_preserves_roster() {
        let dir = tmpdir("inactive-series");
        let mut st = Store::new(Some(dir.clone()));
        let mac = "02:00:00:00:00:01";
        let key = format!("c:{mac}");
        st.touch_seen(mac, 1, NOW - 60);
        st.push(&key, NOW - 60, &[1.0; 6], NOW - 60);
        st.sample_started = Some(NOW - 10);
        st.maintain(NOW);
        assert!(st.series[&key].rows[3].is_empty());
        st.push(&key, NOW - 10, &[3.0; 6], NOW - 10);
        st.sample_started = None;
        st.maintain(NOW);
        st.flush(NOW).unwrap();

        let mut replay = Store::new(Some(dir.clone()));
        replay.load(NOW + TIERS[0].keep + 1);
        assert_eq!(replay.series[&key].rows[3].len(), 1);
        assert_eq!(replay.series[&key].rows[3].row(0), (NOW - 3600, vec![2.0, 1.0, 2.0, 2.0, 2.0, 3.0]));
        st.event(Event { t: NOW, kind: "test".into(), band: None, mac: None, msg: String::new(), kts: None });
        st.maintain(NOW + EVENT_KEEP + 1);
        assert!(st.events.is_empty());
        assert!(!st.series.contains_key(&key));
        assert!(st.seen.contains_key(mac));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn bucket_modes_and_tier_choice() {
        let rows = vec![(0, vec![1.0, 5.0, f32::NAN]), (10, vec![3.0, 2.0, 4.0]), (300, vec![9.0, 9.0, 9.0])];
        let b = bucketize(&View::from_rows(&rows), 300, &[Mean, Min, Sum]);
        assert_eq!(b.len(), 2);
        assert_eq!(b.row(0), [2.0, 2.0, 4.0]);
        assert_eq!(b.t[1], 300);
        assert_eq!([tier_for(3600), tier_for(6 * 3600), tier_for(86400), tier_for(7 * 86400), tier_for(30 * 86400)], [0, 0, 1, 2, 3]);
    }

    #[test]
    fn device_registry_persists_and_seeds_from_history() {
        let d = tmpdir("seen");
        let mut s = Store::new(Some(d.clone()));
        // 名册上线前就有的终端：只有序列
        for t in [NOW - 5 * 86400, NOW - 3600] {
            s.push("c:02:00:00:00:00:01", t, &[-50.0, -55.0, 100.0, 100.0, 0.0, 1.0], NOW);
        }
        s.touch_seen("02:00:00:00:00:02", 0, NOW - 600);
        s.touch_seen("02:00:00:00:00:02", 1, NOW);
        s.set_alias("02:00:00:00:00:03", Some("还没连过的平板".into())).unwrap();
        s.flush(NOW).unwrap();
        let mut r = Store::new(Some(d.clone()));
        r.load(NOW);
        assert_eq!(r.seen["02:00:00:00:00:02"], Seen { first: NOW - 600, last: NOW, band: 1 });
        let old = r.seen["02:00:00:00:00:01"];
        assert_eq!((old.first <= NOW - 5 * 86400 + 3600, old.last >= NOW - 3600 - 900, old.band), (true, true, 1));
        assert_eq!(r.known_macs(), vec!["02:00:00:00:00:01", "02:00:00:00:00:02", "02:00:00:00:00:03"]);
        let _ = std::fs::remove_dir_all(&d);
    }

    const NOW: i64 = 1_800_000_000;

    fn fill(s: &mut Store, from: i64, to: i64) {
        let mut t = from;
        while t <= to {
            s.push("ap", t, &[(t % 600) as f32 / 10.0, 50.0, 1.0], NOW);
            t += 30;
        }
    }

    fn views(s: &Store) -> Vec<View> {
        [3600, 6 * 3600, 86400, 7 * 86400, 30 * 86400].iter().map(|r| s.series["ap"].query(NOW - r, NOW, 100_000, AP.aggs)).collect()
    }

    #[test]
    fn tiers_keep_only_what_views_need() {
        let mut s = Store::new(None);
        fill(&mut s, NOW - 3 * 86400, NOW);
        let r = &s.series["ap"].rows;
        assert_eq!(r[0].len(), 6 * 120 + 1);
        assert!(r[1].len() <= 720 && r[1].len() >= 715, "{}", r[1].len());
        assert!(r[2].len() >= 285 && r[2].len() <= 288, "{}", r[2].len());
        assert!(r[3].len() >= 70 && r[3].len() <= 72, "{}", r[3].len());
        let v = views(&s);
        assert!(v[4].len() >= 72 && v[4].len() <= 73, "{}", v[4].len());
        assert_eq!(v[0].len(), 121);
    }

    #[test]
    fn replay_matches_memory_and_files_are_small() {
        let dir = tmpdir("replay");
        let mut s = Store::new(Some(dir.clone()));
        fill(&mut s, NOW - 3 * 86400, NOW);
        s.event(Event { t: NOW - 100, kind: "radar".into(), band: Some(1), mac: None, msg: "x".into(), kts: Some(5.0) });
        s.set_kts(NOW - 1000, 5.0);
        s.flush(NOW).unwrap();
        let mut s2 = Store::new(Some(dir.clone()));
        assert!(s2.load(NOW) > 1000);
        assert_eq!(views(&s), views(&s2));
        assert_eq!(s2.events.len(), 1);
        assert_eq!(s2.max_kts(NOW - 1000 + 30), 5.0);
        assert_eq!(s2.max_kts(NOW), 0.0);
        let size: u64 = list(&dir, |n| n.ends_with(".gz")).iter().map(|p| std::fs::metadata(p).unwrap().len()).sum();
        assert!(size < 60_000, "{size}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn crash_between_flushes_rebuilds_closed_buckets() {
        let dir = tmpdir("crash");
        let mut s = Store::new(Some(dir.clone()));
        fill(&mut s, NOW - 5 * 3600, NOW - 3600);
        s.flush(NOW).unwrap();
        // 之后又采了 50 分钟，只有原始样本落了盘（模拟桶尚未写盘时断电）
        fill(&mut s, NOW - 3570, NOW - 600);
        s.flush_tier(&dir, &ymd(NOW), 0).unwrap();
        let mut s2 = Store::new(Some(dir.clone()));
        s2.load(NOW);
        assert_eq!(views(&s), views(&s2));
        assert_eq!(s2.series["ap"].unflushed[0], 0, "回放的原始样本本来就在盘上");
        assert!(s2.series["ap"].unflushed[1] > 0, "重建的桶应记为待写，以便下次写盘");
        // 再写一次盘后重启，桶不重复也不缺
        s2.flush(NOW).unwrap();
        let mut s3 = Store::new(Some(dir.clone()));
        s3.load(NOW);
        assert_eq!(views(&s), views(&s3));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 写盘间隔长于原始样本保留期时，被挤出的样本先进待写区，一行不丢、不重复。
    #[test]
    fn rows_evicted_before_flush_are_spilled_not_lost() {
        let dir = tmpdir("spill");
        let mut s = Store::new(Some(dir.clone()));
        // 按实时采集推进（now 随样本走），20 小时不写盘
        let mut t = NOW - 20 * 3600;
        while t <= NOW {
            s.push("ap", t, &[(t % 600) as f32 / 10.0, 50.0, 1.0], t);
            t += 30;
        }
        assert!(!s.pending[0].is_empty(), "超过 6 小时没写盘，最老的原始样本应已转进待写区");
        assert!(s.series["ap"].unflushed[0] <= s.series["ap"].rows[0].len());
        s.flush(NOW).unwrap();
        let mut t0 = Vec::new();
        read_lines(&dir.join(format!("t0-{}.jsonl.gz", ymd(NOW))), |l| {
            t0.push(serde_json::from_str::<SIn>(l).unwrap().t);
        }).unwrap();
        let want: Vec<i64> = (0..).map(|i| NOW - 20 * 3600 + i * 30).take_while(|t| *t <= NOW).collect();
        assert_eq!(t0, want, "每个原始样本恰好写一次、按时间顺序");
        let mut s2 = Store::new(Some(dir.clone()));
        s2.load(NOW);
        assert_eq!(views(&s), views(&s2));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 本机时钟回拨后行不再有序：查询退回逐行过滤，结果与原来的全量过滤相同；倒序的行移出后恢复二分。
    #[test]
    fn clock_step_back_falls_back_to_filter() {
        let mut s = Series::default();
        let aggs = AP.aggs;
        for t in [1000, 1030, 1060, 1090] {
            s.push(t, &[t as f32, 0.0, 0.0], 1100, aggs, [true; 4]);
        }
        // 回拨 70 秒后继续采
        for t in [1020, 1050, 1080] {
            s.push(t, &[t as f32, 0.0, 0.0], 1100, aggs, [true; 4]);
        }
        assert_eq!(s.rows[0].inversions, 1);
        let q = s.query(1040, 1070, 1000, aggs);
        assert_eq!(q.t, [1060, 1050]);
        assert_eq!(s.recent(0, 45, 1090), [1060.0, 1090.0, 1050.0, 1080.0]);
        // 回拨前后的行过期移出后又是有序的
        s.push(1110, &[1110.0, 0.0, 0.0], 1110, aggs, [true; 4]);
        s.prune(1100 + TIERS[0].keep);
        assert_eq!((s.rows[0].inversions, s.rows[0].len(), s.rows[0].front_t()), (0, 1, Some(1110)));
        let mut r = Rows::default();
        for t in [5, 3, 4, 1, 2] {
            r.push_back(t, &[0.0]);
        }
        assert_eq!(r.inversions, 2);
        for left in [1, 1, 0, 0] {
            r.pop_front();
            assert_eq!(r.inversions, left);
        }
    }

    #[test]
    fn rows_storage_roundtrip_and_width() {
        let mut r = Rows::default();
        r.push_back(1, &[1.0, 2.0, 3.0]);
        r.push_back(2, &[4.0]); // 少列补 NaN
        r.push_back(3, &[5.0, 6.0, 7.0, 8.0]); // 多列截断
        assert_eq!(r.len(), 3);
        assert_eq!(r.row(0), (1, vec![1.0, 2.0, 3.0]));
        assert!(r.get(1, 1).unwrap().is_nan());
        assert_eq!(r.row(2), (3, vec![5.0, 6.0, 7.0]));
        assert_eq!(r.get(0, 3), None);
        r.pop_front();
        assert_eq!((r.front_t(), r.back_t(), r.get(0, 0)), (Some(2), Some(3), Some(4.0)));
        r.pop_front();
        r.pop_front();
        r.pop_front();
        assert!(r.is_empty());
        r.push_back(9, &[1.0, 2.0]); // 清空后新宽度
        assert_eq!(r.row(0), (9, vec![1.0, 2.0]));
    }

    #[test]
    fn long_views_keep_spikes_via_max_field() {
        let mut s = Store::new(None);
        let mut t = NOW - 86400;
        while t <= NOW {
            let busy = if t % 7200 == 3600 { 95.0 } else { 10.0 };
            let mut v = vec![f32::NAN; RADIO.names.len()];
            v[0] = busy;
            v[14] = busy;
            s.push("radio1", t, &v, NOW);
            t += 30;
        }
        let q = s.series["radio1"].query(NOW - 7 * 86400, NOW, 1000, RADIO.aggs);
        let max_mean = (0..q.len()).map(|i| q.row(i)[0]).fold(0.0f32, f32::max);
        let max_max = (0..q.len()).map(|i| q.row(i)[14]).fold(0.0f32, f32::max);
        assert!(max_mean < 20.0 && max_max == 95.0, "{max_mean} {max_max}");
    }

    #[test]
    fn migrates_legacy_plain_files() {
        let dir = tmpdir("legacy");
        std::fs::create_dir_all(&dir).unwrap();
        let mut lines = Vec::new();
        let mut t = NOW - 2 * 86400;
        while t <= NOW {
            lines.push(line(0, "ap", t, vec![Some(10.0), Some(50.0), Some(1.0)]).unwrap());
            t += 30;
        }
        lines.push(r#"{"e":{"t":1799999000,"kind":"radar","band":1,"msg":"x"}}"#.into());
        std::fs::write(dir.join(format!("{}.jsonl", ymd(NOW))), lines.join("\n") + "\n").unwrap();
        std::fs::write(dir.join("names.json"), r#"{"02:00:00:00:00:01":{"name":"tv","ip":"192.168.1.5"}}"#).unwrap();
        let mut s = Store::new(Some(dir.clone()));
        s.load(NOW);
        assert_eq!(s.series["ap"].rows[0].len(), 721);
        assert_eq!(s.events.len(), 1);
        assert_eq!(s.dhcp["02:00:00:00:00:01"].name, "tv");
        assert!(list(&dir, is_legacy).is_empty(), "旧文件应已删除");
        let mut s2 = Store::new(Some(dir.clone()));
        s2.load(NOW);
        assert_eq!(views(&s), views(&s2));
        assert_eq!(s2.events.len(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn lanwatch_names_fold_into_dhcp() {
        let dir = tmpdir("lanfold");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("names.json"),
            r#"{"lan":{"02:00:00:00:00:01":{"name":"old-tv","ip":"192.168.1.5"},"02:00:00:00:00:02":{"name":"lan-name","ip":"192.168.1.6"}},
               "dhcp":{"02:00:00:00:00:02":{"name":"dhcp-name","ip":""}}}"#,
        )
        .unwrap();
        let mut s = Store::new(Some(dir.clone()));
        s.load(NOW);
        let a = s.resolve("02:00:00:00:00:01");
        assert_eq!((a.name.as_deref(), a.name_src, a.ip.as_deref()), (Some("old-tv"), "dhcp", Some("192.168.1.5")));
        let b = s.resolve("02:00:00:00:00:02");
        assert_eq!((b.name.as_deref(), b.ip.as_deref()), (Some("dhcp-name"), Some("192.168.1.6")));
        s.flush(NOW).unwrap();
        let txt = std::fs::read_to_string(dir.join("names.json")).unwrap();
        assert!(!txt.contains("\"lan\""), "合并后不再写出 lan");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn prune_by_tier() {
        let dir = tmpdir("prune");
        std::fs::create_dir_all(&dir).unwrap();
        for f in ["t0-", "t1-", "t2-", "t3-", "ev-"] {
            for d in [1, 3, 10, 40] {
                std::fs::write(dir.join(format!("{f}{}.jsonl.gz", ymd(NOW - d * 86400))), b"").unwrap();
            }
        }
        let s = Store::new(Some(dir.clone()));
        s.prune_files(NOW);
        let left: Vec<String> = list(&dir, |_| true).iter().map(|p| p.file_name().unwrap().to_string_lossy()[..3].to_string()).collect();
        let count = |p: &str| left.iter().filter(|x| x.as_str() == p).count();
        assert_eq!((count("t0-"), count("t1-"), count("t2-"), count("t3-"), count("ev-")), (1, 1, 2, 3, 3));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn name_priority_and_alias_persist() {
        let dir = tmpdir("alias");
        let mut s = Store::new(Some(dir.clone()));
        let m = "02:00:00:00:00:01";
        assert_eq!(s.resolve(m).name, None);
        s.set_arp(vec![(m.into(), "192.168.1.5".into())]);
        assert_eq!((s.resolve(m).name, s.resolve(m).ip.as_deref()), (None, Some("192.168.1.5")));
        s.set_dhcp(m, Name { name: "tv-1".into(), ip: "192.168.1.6".into() });
        let r = s.resolve(m);
        assert_eq!((r.name.as_deref(), r.name_src, r.ip.as_deref()), (Some("tv-1"), "dhcp", Some("192.168.1.6")));
        s.set_alias(m, Some(" 客厅电视 ".into())).unwrap();
        let r = s.resolve(m);
        assert_eq!((r.name.as_deref(), r.name_src, r.hostname.as_deref()), (Some("客厅电视"), "alias", Some("tv-1")));
        let mut s2 = Store::new(Some(dir.clone()));
        s2.load(0);
        assert_eq!(s2.resolve(m).name.as_deref(), Some("客厅电视"));
        s2.set_alias(m, Some("  ".into())).unwrap();
        assert_eq!(s2.resolve(m).name_src, "");
        // 借用版与 resolve 一致
        for st in [&s, &s2] {
            for mac in [m, "02:00:00:00:00:09"] {
                let r = st.resolve(mac);
                assert_eq!((st.name(mac), st.ip(mac)), (r.name.as_deref(), r.ip.as_deref()));
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
