//! Stable user-facing metadata for resolver/engine/API error codes.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ErrorMeta {
    pub title: &'static str,
    pub user_message: &'static str,
    pub retryable: bool,
    pub structural: bool,
}

pub fn meta(code: &str) -> ErrorMeta {
    match code {
        "password_room" => ErrorMeta { title: "开播-密码", user_message: "直播间正在直播，但需要房间密码", retryable: true, structural: false },
        "paid_room" => ErrorMeta { title: "开播-付费", user_message: "直播间正在直播，但当前账号平台余额不足", retryable: true, structural: false },
        "room_full" => ErrorMeta { title: "开播-人满", user_message: "直播间正在直播，但当前人数已满，人数下降后会自动重试", retryable: true, structural: false },
        "auth_required" => ErrorMeta { title: "需要登录", user_message: "需要配置有效 Cookie 或登录账号", retryable: true, structural: true },
        "risk_controlled" => ErrorMeta { title: "平台风控", user_message: "平台限制了当前请求，请稍后重试", retryable: true, structural: false },
        "region_blocked" => ErrorMeta { title: "区域限制", user_message: "当前网络区域无法访问该内容，请检查代理", retryable: true, structural: false },
        "rate_limited" => ErrorMeta { title: "请求过于频繁", user_message: "平台限流，请稍后重试", retryable: true, structural: false },
        "transport" => ErrorMeta { title: "网络请求失败", user_message: "无法连接平台或服务，请检查网络和代理", retryable: true, structural: false },
        "upstream_changed" => ErrorMeta { title: "平台接口异常", user_message: "平台返回了无法识别的数据，接口可能变化", retryable: true, structural: true },
        "invalid_input" => ErrorMeta { title: "输入无效", user_message: "请检查直播间链接或输入内容", retryable: false, structural: true },
        "not_found" => ErrorMeta { title: "找不到直播间", user_message: "主播或直播间不存在", retryable: false, structural: true },
        "signer_failed" => ErrorMeta { title: "签名失败", user_message: "平台签名计算失败，请稍后重试", retryable: true, structural: true },
        "unsupported" => ErrorMeta { title: "暂不支持", user_message: "当前平台或功能暂不支持", retryable: false, structural: true },
        _ => ErrorMeta { title: "异常", user_message: "操作失败，请查看日志或稍后重试", retryable: true, structural: false },
    }
}
