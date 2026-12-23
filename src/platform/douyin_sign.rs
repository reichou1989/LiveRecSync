//! 抖音网页端 `a_bogus` 签名器的纯 Rust 移植。
//!
//! 算法逐项对应参考仓库 `reference/DouyinLiveRecorder/src/ab_sign.py`（不依赖 Node/Python）：
//!   * 自实现 SM3（`sm3_digest`）；
//!   * RC4（`rc4_encrypt`）；
//!   * 魔改 Base64 表 s0..s4 与位掩码编码（`result_encrypt`）；
//!   * 固定的随机前缀（参考实现里的“随机数”其实是固定浮点表，本移植保留同一张表）；
//!   * 固定环境指纹、`aid=6383`、`pageId=110624` 等配置；
//!   * 起始时间为 `int(time.time() * 1000)`，结束时间为起始时间 + 100ms。
//!
//! 与参考实现唯一有意为之的差异：参考实现直接读取系统时钟；这里把起始毫秒时间戳参数化，
//! 便于用冻结时钟做逐字符 parity 测试。`abogus()` 取当前系统时间，`abogus_with_time()`
//! 允许调用方/测试注入时间。
//!
//! 注意：`a_bogus` 的输出字符表 s4 含 `/` 与 `-`，并以 `=` 结尾。参考实现把结果原样拼进 URL
//! query（不做 percent-encoding）；`/` 与 `=` 在 query 组件中合法，因此本模块也返回原始字符串，
//! 调用方不要对它再次 URL 编码。输出中不含 `&`、`?`、`#`、`%`、空白或控制字符。

/// 生成当前时刻的 `a_bogus`。
///
/// * `query`：待签名 URL 的原始 query 字符串（不含开头的 `?`，也不含 `a_bogus` 参数），
///   必须与实际请求中 `a_bogus` 之前的 query 完全一致。
/// * `user_agent`：与实际 HTTP 请求头 `User-Agent` 完全一致的 UA。
///
/// 返回的字符串以 `=` 结尾，可直接追加到 `&a_bogus=` 之后。
pub fn abogus(query: &str, user_agent: &str) -> Result<String, String> {
    abogus_with_time(query, user_agent, None)
}

/// 可注入起始毫秒时间戳的 `a_bogus`。
///
/// `now_ms = Some(ms)` 时等价于把参考实现的 `time.time()` 冻结为 `ms / 1000.0`（要求 `ms >= 0`）；
/// `None` 时读取当前系统时间（Unix 纪元以来的毫秒数，截断到毫秒）。
///
/// 参考实现的“随机前缀”来自固定表，因此同一 `(query, user_agent, now_ms)` 的输出完全确定。
pub fn abogus_with_time(query: &str, user_agent: &str, now_ms: Option<i64>) -> Result<String, String> {
    let start_time = match now_ms {
        Some(ms) => {
            if ms < 0 {
                return Err("签名时间戳不能为负数".to_string());
            }
            ms
        }
        None => current_time_ms()?,
    };

    // 参考实现 ab_sign() 中的固定窗口环境指纹（17 个字段，用 | 连接，共 65 个 ASCII 字符）。
    const WINDOW_ENV_STR: &str = "1920|1080|1920|1040|0|30|0|0|1872|92|1920|1040|1857|92|1|24|Win32";
    // 参考实现 generate_rc4_bb_str() 的默认 suffix 与 arguments。
    const SUFFIX: &str = "cus";
    const ARGUMENTS: [i64; 3] = [0, 1, 14];

    let mut long_str = generate_random_str();
    long_str.push_str(&generate_rc4_bb_str(
        query,
        user_agent,
        WINDOW_ENV_STR,
        SUFFIX,
        ARGUMENTS,
        start_time,
    )?);
    let mut result = result_encrypt(&long_str, "s4")?;
    result.push('=');
    Ok(result)
}

fn current_time_ms() -> Result<i64, String> {
    let elapsed = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_err(|_| "系统时间早于 Unix 纪元，无法生成 a_bogus 时间戳".to_string())?;
    i64::try_from(elapsed.as_millis()).map_err(|_| "系统时间超出可表示范围，无法生成 a_bogus 时间戳".to_string())
}

/// SM3 压缩函数使用的布尔函数 FF_j。
fn sm3_ff(j: usize, x: u32, y: u32, z: u32) -> u32 {
    if j < 16 {
        x ^ y ^ z
    } else {
        (x & y) | (x & z) | (y & z)
    }
}

/// SM3 压缩函数使用的布尔函数 GG_j。
fn sm3_gg(j: usize, x: u32, y: u32, z: u32) -> u32 {
    if j < 16 {
        x ^ y ^ z
    } else {
        (x & y) | ((!x) & z)
    }
}

/// 对一个 64 字节分块执行 SM3 压缩，并更新寄存器 `v`。
fn sm3_compress(v: &mut [u32; 8], block: &[u8]) {
    debug_assert_eq!(block.len(), 64);
    let mut w = [0u32; 68];
    for t in 0..16 {
        let base = 4 * t;
        w[t] = u32::from_be_bytes([block[base], block[base + 1], block[base + 2], block[base + 3]]);
    }
    for j in 16..68 {
        let a = w[j - 16] ^ w[j - 9] ^ w[j - 3].rotate_left(15);
        let a = a ^ a.rotate_left(15) ^ a.rotate_left(23);
        w[j] = a ^ w[j - 13].rotate_left(7) ^ w[j - 6];
    }
    let mut w1 = [0u32; 64];
    for j in 0..64 {
        w1[j] = w[j] ^ w[j + 4];
    }

    let mut a = v[0];
    let mut b = v[1];
    let mut c = v[2];
    let mut d = v[3];
    let mut e = v[4];
    let mut f = v[5];
    let mut g = v[6];
    let mut h = v[7];

    for j in 0..64 {
        let t_j: u32 = if j < 16 { 0x79cc_4519 } else { 0x7a87_9d8a };
        let a12 = a.rotate_left(12);
        let ss1 = a12.wrapping_add(e).wrapping_add(t_j.rotate_left(j as u32)).rotate_left(7);
        let ss2 = ss1 ^ a12;
        let tt1 = sm3_ff(j, a, b, c).wrapping_add(d).wrapping_add(ss2).wrapping_add(w1[j]);
        let tt2 = sm3_gg(j, e, f, g).wrapping_add(h).wrapping_add(ss1).wrapping_add(w[j]);

        d = c;
        c = b.rotate_left(9);
        b = a;
        a = tt1;
        h = g;
        g = f.rotate_left(19);
        f = e;
        e = tt2 ^ tt2.rotate_left(9) ^ tt2.rotate_left(17);
    }

    v[0] ^= a;
    v[1] ^= b;
    v[2] ^= c;
    v[3] ^= d;
    v[4] ^= e;
    v[5] ^= f;
    v[6] ^= g;
    v[7] ^= h;
}

/// 标准 SM3 摘要（GB/T 32905-2016）。返回 32 字节大端摘要。
fn sm3_digest(data: &[u8]) -> [u8; 32] {
    let mut v: [u32; 8] = [
        0x7380_166f,
        0x4914_b2b9,
        0x1724_42d7,
        0xda8a_0600,
        0xa96f_30bc,
        0x1631_38aa,
        0xe38d_ee4d,
        0xb0fb_0e4e,
    ];

    // 填充：0x80，补 0 到 len % 64 == 56，再写 8 字节大端比特长度。
    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut msg = Vec::with_capacity(data.len() + 72);
    msg.extend_from_slice(data);
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());

    for block in msg.chunks_exact(64) {
        sm3_compress(&mut v, block);
    }

    let mut out = [0u8; 32];
    for (i, word) in v.iter().enumerate() {
        out[i * 4..i * 4 + 4].copy_from_slice(&word.to_be_bytes());
    }
    out
}

/// RC4 加密（与参考实现同样以 Unicode 码点参与运算，而不是 UTF-8 字节）。
///
/// 参考实现 `rc4_encrypt(plaintext, key)` 对 `plaintext` 的每个字符取 `ord(char)` 与密钥流字节
/// 异或后 `chr()` 回去。对 ASCII 输入这等价于按字节 RC4；对非 ASCII 输入（例如 UA 之外的理论
/// 输入）本函数同样按码点异或，以保持与参考实现一致。
fn rc4_encrypt(plaintext: &str, key: &str) -> Result<String, String> {
    let key_codes: Vec<u32> = key.chars().map(|c| c as u32).collect();
    if key_codes.is_empty() {
        return Err("RC4 密钥不能为空".to_string());
    }

    let mut s = [0u8; 256];
    for (i, slot) in s.iter_mut().enumerate() {
        *slot = i as u8;
    }

    // 使用密钥对状态数组进行置换。
    let mut j: usize = 0;
    for i in 0..256 {
        j = (j + s[i] as usize + (key_codes[i % key_codes.len()] as usize)) % 256;
        s.swap(i, j);
    }

    // 生成密钥流并加密。
    let mut i: usize = 0;
    j = 0;
    let mut result = String::with_capacity(plaintext.len());
    for ch in plaintext.chars() {
        i = (i + 1) % 256;
        j = (j + s[i] as usize) % 256;
        s.swap(i, j);
        let t = (s[i] as usize + s[j] as usize) % 256;
        let out = (ch as u32) ^ (s[t] as u32);
        let decoded = char::from_u32(out).ok_or_else(|| "RC4 输出包含无效的 Unicode 码点".to_string())?;
        result.push(decoded);
    }
    Ok(result)
}

// 参考实现 result_encrypt() 中的魔改 Base64 编码表。s0..s2 末尾带 '='，s3/s4 为 64 字符表。
const TABLE_S0: &str = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/=";
const TABLE_S1: &str = "Dkdpgh4ZKsQB80/Mfvw36XI1R25+WUAlEi7NLboqYTOPuzmFjJnryx9HVGcaStCe=";
const TABLE_S2: &str = "Dkdpgh4ZKsQB80/Mfvw36XI1R25-WUAlEi7NLboqYTOPuzmFjJnryx9HVGcaStCe=";
const TABLE_S3: &str = "ckdp1h4ZKsUB80/Mfvw36XIgR25+WQAlEi7NLboqYTOPuzmFjJnryx9HVGDaStCe";
const TABLE_S4: &str = "Dkdpgh2ZmsQB80/MfvV36XI1R45-WUAlEixNLwoqYTOPuzKFjJnry79HbGcaStCe";

fn encoding_table(num: &str) -> Result<&'static str, String> {
    match num {
        "s0" => Ok(TABLE_S0),
        "s1" => Ok(TABLE_S1),
        "s2" => Ok(TABLE_S2),
        "s3" => Ok(TABLE_S3),
        "s4" => Ok(TABLE_S4),
        other => Err(format!("未知的编码表编号：{other}")),
    }
}

/// 参考实现 `get_long_int(round_num, long_str)`：每轮取 3 个字符的码点拼成 24 位整数。
///
/// Python 的整数没有位宽限制，但后续只使用 `long_int & masks[index]` 的低 24 位，因此这里对
/// 64 位拼接结果取低 24 位即可逐位一致（即使字符码点大于 255）。
fn get_long_int(round_num: usize, chars: &[u32]) -> u32 {
    let base = round_num * 3;
    let c1 = chars.get(base).copied().unwrap_or(0) as u64;
    let c2 = chars.get(base + 1).copied().unwrap_or(0) as u64;
    let c3 = chars.get(base + 2).copied().unwrap_or(0) as u64;
    (((c1 << 16) | (c2 << 8) | c3) & 0x00ff_ffff) as u32
}

/// 参考实现 `result_encrypt(long_str, num)`：用 s0..s4 之一做魔改 Base64 编码。
///
/// 注意：与标准 Base64 不同，输入按 Unicode 码点每 3 个一组、输出每 3 个输入码点产生 4 个字符；
/// 末尾不足 3 个时按 0 补齐。`total_chars = ceil(len / 3 * 4)`。
fn result_encrypt(long_str: &str, num: &str) -> Result<String, String> {
    let table = encoding_table(num)?;
    let table_chars: Vec<char> = table.chars().collect();
    let chars: Vec<u32> = long_str.chars().map(|c| c as u32).collect();
    let n = chars.len();
    if n == 0 {
        return Ok(String::new());
    }
    // math.ceil(len(long_str) / 3 * 4) == ceil(4n / 3) == (4n + 2) / 3（整数除法）。
    let total_chars = (4 * n + 2) / 3;
    const MASKS: [u32; 4] = [0x00fc_0000, 0x0003_f000, 0x0000_0fc0, 0x0000_003f];
    const SHIFTS: [u32; 4] = [18, 12, 6, 0];

    let mut result = String::with_capacity(total_chars);
    for i in 0..total_chars {
        let round_num = i / 4;
        let long_int = get_long_int(round_num, &chars);
        let index = i % 4;
        let char_index = ((long_int & MASKS[index]) >> SHIFTS[index]) as usize;
        let ch = table_chars
            .get(char_index)
            .copied()
            .ok_or_else(|| format!("编码表 {num} 索引越界：{char_index}"))?;
        result.push(ch);
    }
    Ok(result)
}

/// 参考实现 `gener_random(random_num, option)`：把随机数两个字节与 option 做位交错混合。
fn gener_random(random_num: u32, option: [u8; 2]) -> [u8; 4] {
    let byte1 = (random_num & 255) as u8;
    let byte2 = ((random_num >> 8) & 255) as u8;
    [
        (byte1 & 170) | (option[0] & 85),
        (byte1 & 85) | (option[0] & 170),
        (byte2 & 170) | (option[1] & 85),
        (byte2 & 85) | (option[1] & 170),
    ]
}

/// 参考实现 `generate_random_str()`：所谓“随机”实际是固定浮点表 `[0.123456789, 0.987654321, 0.555555555]`。
///
/// 为保持与参考实现逐字节一致，这里保留同样的表与 `int(value * 10000)` 截断（得到 1234/9876/5555）。
/// 这是算法协议的一部分，不是安全随机数；不要用系统随机源替换，否则无法与参考实现 parity。
fn generate_random_str() -> String {
    const RANDOM_VALUES: [f64; 3] = [0.123456789, 0.987654321, 0.555555555];
    let mut bytes = [0u8; 12];
    let r0 = (RANDOM_VALUES[0] * 10000.0) as u32;
    let r1 = (RANDOM_VALUES[1] * 10000.0) as u32;
    let r2 = (RANDOM_VALUES[2] * 10000.0) as u32;
    bytes[0..4].copy_from_slice(&gener_random(r0, [3, 45]));
    bytes[4..8].copy_from_slice(&gener_random(r1, [1, 0]));
    bytes[8..12].copy_from_slice(&gener_random(r2, [1, 5]));
    bytes.iter().map(|&b| b as char).collect()
}

/// 参考实现 `split_to_bytes(num)`：取整数的 4 个大端字节。
fn split_to_bytes(num: i64) -> [u8; 4] {
    [
        ((num >> 24) & 255) as u8,
        ((num >> 16) & 255) as u8,
        ((num >> 8) & 255) as u8,
        (num & 255) as u8,
    ]
}

/// 参考实现 `generate_rc4_bb_str()`：组装指纹字节数组并做 RC4。
///
/// 返回值是“码点字符串”（每个字符的码点在 0..=255 之间），随后会与固定随机前缀拼接再做 s4 编码。
/// 所有字节下标与参考实现保持一致，便于逐行核对；配置常量（aid/pageId 等）也来自参考实现。
fn generate_rc4_bb_str(
    url_search_params: &str,
    user_agent: &str,
    window_env_str: &str,
    suffix: &str,
    arguments: [i64; 3],
    start_time: i64,
) -> Result<String, String> {
    if start_time < 0 {
        return Err("签名时间戳不能为负数".to_string());
    }
    let end_time = start_time.checked_add(100).ok_or_else(|| "签名时间戳溢出".to_string())?;

    // 参考实现的 b 是一个稀疏 dict；这里用长度为 73 的字节数组表示所有实际参与计算的槽位。
    // 少数槽位（b[10]、b[15]、b[16]、b[19]、b[51]、b[56]、b[64]）在参考实现里保存的是整数/对象，
    // 这里直接用局部变量或常量表达，只把最终用到的字节写入 b。
    let mut b = [0u8; 73];

    // 1) 三次 SM3 派生：query+suffix 两次、suffix 两次、UA 经 RC4 + s3 编码后再 SM3。
    let url_search_params_list = sm3_digest(&sm3_digest(format!("{url_search_params}{suffix}").as_bytes()));
    let cus = sm3_digest(&sm3_digest(suffix.as_bytes()));
    // ua_key = chr(0) + chr(1) + chr(14)
    let ua_key = "\u{0000}\u{0001}\u{000e}";
    let ua_encrypted = rc4_encrypt(user_agent, ua_key)?;
    let ua_encoded = result_encrypt(&ua_encrypted, "s3")?;
    let ua = sm3_digest(ua_encoded.as_bytes());

    // 2) 固定配置与时间戳。
    const AID: i64 = 6383;
    const PAGE_ID: i64 = 110624;

    b[8] = 3; // 固定配置
    b[18] = 44; // 固定配置

    // 起始时间 b[16] 的字节与高位（参考实现用 /256/256/256/256 做整除，对非负整数等价于右移）。
    let start_bytes = split_to_bytes(start_time);
    b[20] = start_bytes[0];
    b[21] = start_bytes[1];
    b[22] = start_bytes[2];
    b[23] = start_bytes[3];
    b[24] = ((start_time >> 32) & 255) as u8;
    b[25] = ((start_time >> 40) & 255) as u8;

    // arguments = [0, 1, 14]（默认值）。
    let arg0_bytes = split_to_bytes(arguments[0]);
    b[26] = arg0_bytes[0];
    b[27] = arg0_bytes[1];
    b[28] = arg0_bytes[2];
    b[29] = arg0_bytes[3];

    b[30] = ((arguments[1] / 256) & 255) as u8;
    b[31] = ((arguments[1] % 256) & 255) as u8;

    let arg1_bytes = split_to_bytes(arguments[1]);
    b[32] = arg1_bytes[0];
    b[33] = arg1_bytes[1];

    let arg2_bytes = split_to_bytes(arguments[2]);
    b[34] = arg2_bytes[0];
    b[35] = arg2_bytes[1];
    b[36] = arg2_bytes[2];
    b[37] = arg2_bytes[3];

    // 3) 三次 SM3 结果中选取的校验字节。
    b[38] = url_search_params_list[21];
    b[39] = url_search_params_list[22];
    b[40] = cus[21];
    b[41] = cus[22];
    b[42] = ua[23];
    b[43] = ua[24];

    // 4) 结束时间 = 起始时间 + 100ms。
    let end_bytes = split_to_bytes(end_time);
    b[44] = end_bytes[0];
    b[45] = end_bytes[1];
    b[46] = end_bytes[2];
    b[47] = end_bytes[3];
    b[48] = b[8];
    b[49] = ((end_time >> 32) & 255) as u8;
    b[50] = ((end_time >> 40) & 255) as u8;

    // 5) 页面/应用配置：pageId = 110624，aid = 6383。
    b[51] = (PAGE_ID & 255) as u8;
    let page_id_bytes = split_to_bytes(PAGE_ID);
    b[52] = page_id_bytes[0];
    b[53] = page_id_bytes[1];
    b[54] = page_id_bytes[2];
    b[55] = page_id_bytes[3];

    b[56] = (AID & 255) as u8;
    b[57] = (AID & 255) as u8;
    b[58] = ((AID >> 8) & 255) as u8;
    b[59] = ((AID >> 16) & 255) as u8;
    b[60] = ((AID >> 24) & 255) as u8;

    // 6) 环境指纹：按 Unicode 码点取 ord；标准指纹为 ASCII，因此长度 65。
    let window_env_codes: Vec<u32> = window_env_str.chars().map(|c| c as u32).collect();
    let env_len = window_env_codes.len();
    b[64] = (env_len & 255) as u8;
    b[65] = (env_len & 255) as u8;
    b[66] = ((env_len >> 8) & 255) as u8;

    b[69] = 0;
    b[70] = 0;
    b[71] = 0;

    // 7) 异或校验和。顺序与参考实现完全一致。
    const CHECKSUM_INDICES: [usize; 43] = [
        18, 20, 26, 30, 38, 40, 42, 21, 27, 31, 35, 39, 41, 43, 22, 28, 32, 36, 23, 29, 33, 37, 44, 45, 46, 47, 48, 49,
        50, 24, 25, 52, 53, 54, 55, 57, 58, 59, 60, 65, 66, 70, 71,
    ];
    let mut checksum: u8 = 0;
    for &idx in &CHECKSUM_INDICES {
        checksum ^= b[idx];
    }
    b[72] = checksum;

    // 8) 最终字节序列 = 44 个固定槽位 + 环境指纹码点 + 校验和。
    const BB_INDICES: [usize; 44] = [
        18, 20, 52, 26, 30, 34, 58, 38, 40, 53, 42, 21, 27, 54, 55, 31, 35, 57, 39, 41, 43, 22, 28, 32, 60, 36, 23, 29,
        33, 37, 44, 45, 59, 46, 47, 48, 49, 50, 24, 25, 65, 66, 70, 71,
    ];
    let mut bb: Vec<u32> = Vec::with_capacity(BB_INDICES.len() + window_env_codes.len() + 1);
    for &idx in &BB_INDICES {
        bb.push(b[idx] as u32);
    }
    bb.extend_from_slice(&window_env_codes);
    bb.push(b[72] as u32);

    let mut plain = String::with_capacity(bb.len());
    for cp in bb {
        let ch = char::from_u32(cp).ok_or_else(|| "指纹字节序列包含无效的 Unicode 码点".to_string())?;
        plain.push(ch);
    }

    // 最终用单字节密钥 chr(121) == 'y' 做 RC4。
    rc4_encrypt(&plain, "y")
}

#[cfg(test)]
mod tests {
    use super::*;

    const UA_CHROME_131: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";
    const UA_QQ_116: &str = "Mozilla/5.0 (Windows NT 10.0; WOW64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/116.0.5845.97 Safari/537.36";
    const WEB_QUERY: &str = "aid=6383&app_name=douyin_web&live_id=1&device_platform=web&language=zh-CN&browser_language=zh-CN&browser_platform=Win32&browser_name=Chrome&browser_version=116.0.0.0&web_rid=80017709309&msToken=";
    const WEB_QUERY_2: &str = "aid=6383&app_name=douyin_web&live_id=1&device_platform=web&language=zh-CN&browser_language=zh-CN&browser_platform=Win32&browser_name=Chrome&browser_version=116.0.0.0&web_rid=test_room_01&msToken=";
    const SHORT_QUERY: &str = "aid=6383&app_name=douyin_web&live_id=1&device_platform=web&language=zh-CN&web_rid=abcXYZ_123&msToken=";

    /// 用 bundled Python 运行参考 `ab_sign.py`，把 `time.time` 冻结为下列浮点值后得到的输出。
    /// 生成方式（参考仓库未修改）：
    ///   m.time.time = lambda: 1700000000.0; m.ab_sign(WEB_QUERY, UA_CHROME_131)
    /// 时间戳毫秒 = int(time.time() * 1000)。所有输出长度均为 164，以 '=' 结尾。
    const GOLDEN: [(&str, &str, i64, &str); 5] = [
        (
            WEB_QUERY,
            UA_CHROME_131,
            1_700_000_000_000,
            "E7mhBmg6mEVNgf6X56KLfY3q6Ie3YX9I0HViMD2fvnftqL39HMYD9exoIBGvXKWjwG/-IeYjy4hbO3xprQAjM36UHWwEUdQ2mgWkKl5Q5I0j53iruyRDntmF4vj3SFlm5XNAEOk0y75rKb70Woqe-vIlO62-zo0/95S=",
        ),
        (
            WEB_QUERY_2,
            UA_CHROME_131,
            1_735_689_600_250,
            "E7mhBmg6mEVNgf6X54KLfY3q6vB3YX750HViMD2fKdftxL39HMPc9exoxZsvftyjxs/gIeYjy4hbO3xprQAjM36UHWwEUdQ2mgWkKl5Q5I0j53iruyRDntmF4vj3SFlm5XNAEOk0y75rKb70Woqe-vIlO62-zo0/9Aj=",
        ),
        (
            SHORT_QUERY,
            UA_QQ_116,
            1_750_000_000_125,
            "E7mhBmg6mEVNgf6X5ldLfY3q6Re3YUv30HViMD2fUV3ZQL39HMTt9exobHzvbomjxG/ZIeYjy4hbO3xprQAjM36UHWwEUdQ2mgWkKl5Q5I0j53iruyRDntmF4vj3SFlm5XNAEOk0y75rKb70Woqe-vIlO62-zo0/9lR=",
        ),
        (
            "",
            UA_CHROME_131,
            1_797_000_000_000,
            "E7mhBmg6mEVNgf6X5A2LfY3q6fe3YXHb0HViMD2fvxftkg39HMYD9exoSzkvr/WjFT/nIeYjy4hbO3xprQAjM36UHWwEUdQ2mgWkKl5Q5I0j53iruyRDntmF4vj3SFlm5XNAEOk0y75rKb70Woqe-vIlO62-zo0/9Wb=",
        ),
        (
            "aid=6383&web_rid=\u{4e2d}\u{6587}&msToken=",
            UA_CHROME_131,
            1_700_000_000_000,
            "E7mhBmg6mEVNgf6X56KLfY3q6vr3YX9I0HViMD2fJnftqL39HMYD9exoIBGvXKWjwG/-IeYjy4hbO3xprQAjM36UHWwEUdQ2mgWkKl5Q5I0j53iruyRDntmF4vj3SFlm5XNAEOk0y75rKb70Woqe-vIlO62-zo0/9Xj=",
        ),
    ];

    #[test]
    fn abogus_matches_python_reference_under_frozen_clock() {
        for (query, ua, now_ms, expected) in GOLDEN {
            let got = abogus_with_time(query, ua, Some(now_ms)).expect("frozen-clock signing must succeed");
            assert_eq!(got, expected, "a_bogus mismatch for query={query:?} ua_len={} now_ms={now_ms}", ua.len());
        }
    }

    #[test]
    fn abogus_output_is_non_empty_and_query_safe() {
        for (query, ua, now_ms, _) in GOLDEN {
            let out = abogus_with_time(query, ua, Some(now_ms)).unwrap();
            assert!(!out.is_empty());
            assert_eq!(out.len(), 164, "reference output is always 164 chars for the fixed env");
            assert!(out.ends_with('='));
            assert_eq!(out.matches('=').count(), 1, "only the trailing '=' terminator");
            let body = &out[..out.len() - 1];
            // s4 表字符集：字母、数字、'/'、'-'。'/' 在 query 组件中合法，参考实现也不编码它。
            assert!(body.chars().all(|c| TABLE_S4.contains(c)), "unexpected char in {out:?}");
            // 不能包含会截断/改变 query 结构的字符或空白。
            for forbidden in ['&', '?', '#', '%', '+', ' ', '\t', '\r', '\n'] {
                assert!(!out.contains(forbidden), "output contains forbidden {forbidden:?}");
            }
        }
    }

    #[test]
    fn abogus_is_deterministic_and_sensitive_to_inputs() {
        let a = abogus_with_time(WEB_QUERY, UA_CHROME_131, Some(1_700_000_000_000)).unwrap();
        let b = abogus_with_time(WEB_QUERY, UA_CHROME_131, Some(1_700_000_000_000)).unwrap();
        assert_eq!(a, b, "fixed random table + frozen clock must be deterministic");

        // 1ms 之差会同时改变起始/结束时间字节。
        let later = abogus_with_time(WEB_QUERY, UA_CHROME_131, Some(1_700_000_000_001)).unwrap();
        assert_ne!(a, later);

        // query 变化。
        let other_query = abogus_with_time(WEB_QUERY_2, UA_CHROME_131, Some(1_700_000_000_000)).unwrap();
        assert_ne!(a, other_query);

        // UA 变化。
        let other_ua = abogus_with_time(WEB_QUERY, UA_QQ_116, Some(1_700_000_000_000)).unwrap();
        assert_ne!(a, other_ua);
    }

    #[test]
    fn abogus_live_clock_entrypoint_returns_valid_shape() {
        // 不冻结时间：只断言形状/字符集，不断言具体值（参考实现同样依赖当前时间）。
        let out = abogus(WEB_QUERY, UA_CHROME_131).expect("system clock should be available");
        assert_eq!(out.len(), 164);
        assert!(out.ends_with('='));
        assert!(out[..out.len() - 1].chars().all(|c| TABLE_S4.contains(c)));
        let again = abogus_with_time(WEB_QUERY, UA_CHROME_131, None).unwrap();
        assert_eq!(again.len(), 164);
    }

    #[test]
    fn invalid_injected_time_is_rejected_without_panicking() {
        assert!(abogus_with_time(WEB_QUERY, UA_CHROME_131, Some(-1)).is_err());
        // start + 100 溢出 i64：参考实现是任意精度整数，这里显式报错而不是 panic/wrap。
        assert!(abogus_with_time(WEB_QUERY, UA_CHROME_131, Some(i64::MAX)).is_err());
        assert!(abogus_with_time(WEB_QUERY, UA_CHROME_131, Some(0)).is_ok());
    }

    #[test]
    fn sm3_matches_standard_vectors() {
        assert_eq!(hex::encode(sm3_digest(b"abc")), "66c7f0f462eeedd9d1f2d46bdc10e4e24167c4875cf2f7a2297da02b8f4ba8e0");
        assert_eq!(hex::encode(sm3_digest(b"")), "1ab21d8355cfa17f8e61194831e81a8f22bec8c728fefb747ed035eb5082aa2b");
        assert_eq!(
            hex::encode(sm3_digest(b"abcdabcdabcdabcdabcdabcdabcdabcdabcdabcdabcdabcdabcdabcdabcdabcd")),
            "debe9ff92275b8a138604889c18e5a4d6fdb70e5387e5765293dcba39c0c5732"
        );
        // 多分块（>64 字节）且长度跨越填充边界；期望值同样由参考实现的 SM3 导出。
        let long = "a".repeat(1000);
        assert_eq!(hex::encode(sm3_digest(long.as_bytes())), "f4bedca973227d45c5b822551d2e762d4cfb0e9af70b241452545727b5fb046f");
    }

    #[test]
    fn rc4_matches_reference_codepoint_semantics() {
        // 参考：m.rc4_encrypt("Hello, 世界!", chr(0)+chr(1)+chr(14)) 的 ord 列表。
        let out = rc4_encrypt("Hello, \u{4e16}\u{754c}!", "\u{0000}\u{0001}\u{000e}").unwrap();
        let codes: Vec<u32> = out.chars().map(|c| c as u32).collect();
        assert_eq!(codes, vec![144, 140, 130, 248, 172, 164, 81, 20126, 30024, 17]);
        assert!(rc4_encrypt("abc", "").is_err());
    }

    #[test]
    fn custom_base64_matches_reference_vectors() {
        assert_eq!(result_encrypt("abcdef", "s4").unwrap(), "RIsN42Xo");
        // 空输入在参考实现里 total_chars=0，返回空串（最终 ab_sign 总会先拼入随机前缀）。
        assert_eq!(result_encrypt("", "s4").unwrap(), "");
        assert!(result_encrypt("abc", "s9").is_err());

        // UA 经 RC4(ua_key) 后再用 s3 编码、再 SM3 的中间值（由参考实现直接导出）。
        let ua_key = "\u{0000}\u{0001}\u{000e}";
        let rc4_ua = rc4_encrypt(UA_CHROME_131, ua_key).unwrap();
        let s3 = result_encrypt(&rc4_ua, "s3").unwrap();
        assert_eq!(
            s3,
            "bR56e5eL1UWJZzLu+6p1oDtQ29cgAb+TqM+cEkfgro0MGletrmWdcYYS0tdOVdAxW1mO4pTXAIg2R06ZAA//vWBxF+MHrBa+oFq++HVAC2aYAkWr+zMKqDgUvL/LhIzAPgdxAQZRLNys24865urS"
        );
        assert_eq!(
            hex::encode(sm3_digest(s3.as_bytes())),
            "23a5d6b9971402658582a1f1023c062941d9e0fbba3e16f7268dfdbda610f6fe"
        );
    }

    #[test]
    fn fixed_random_prefix_matches_reference() {
        let prefix: Vec<u32> = generate_random_str().chars().map(|c| c as u32).collect();
        assert_eq!(prefix, vec![131, 82, 5, 44, 129, 20, 34, 4, 163, 17, 5, 21]);
        assert_eq!(prefix.len(), 12);
    }

    #[test]
    fn fingerprint_body_matches_reference_length_and_prefix() {
        // 参考 generate_rc4_bb_str() 对第一组输入输出 110 个码点；开头若干码点如下。
        let body = generate_rc4_bb_str(
            WEB_QUERY,
            UA_CHROME_131,
            "1920|1080|1920|1040|0|30|0|0|1872|92|1920|1040|1857|92|1|24|Win32",
            "cus",
            [0, 1, 14],
            1_700_000_000_000,
        )
        .unwrap();
        let codes: Vec<u32> = body.chars().map(|c| c as u32).collect();
        assert_eq!(codes.len(), 110);
        assert_eq!(&codes[..12], &[105, 75, 164, 66, 132, 231, 81, 111, 211, 161, 93, 150]);
        assert!(codes.iter().all(|&c| c <= 255));
        assert!(generate_rc4_bb_str(WEB_QUERY, UA_CHROME_131, "x", "cus", [0, 1, 14], -1).is_err());
        assert!(generate_rc4_bb_str(WEB_QUERY, UA_CHROME_131, "x", "cus", [0, 1, 14], i64::MAX).is_err());
    }
}
