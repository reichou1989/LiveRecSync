/* 直播录传前端（无构建、无依赖；全部数据来自后端真实 API） */
"use strict";

import { createLogPage } from "./logs.js";
import { createRemoteHostsView } from "./remote_hosts_view.js";
import { createRoomsUi } from "./rooms.js";
import { createRecordingsUi } from "./recordings.js";
import { createSelfCheckUi } from "./self_check.js";
import { createNotificationsUi } from "./notifications.js";

const $ = (sel, root) => (root || document).querySelector(sel);
const $$ = (sel, root) => Array.from((root || document).querySelectorAll(sel));

/* ------------------------------ 常量 ------------------------------ */

const PLATFORM_LABELS = { bilibili: "B站", douyin: "抖音", soop: "SOOP", pandatv: "PandaTV" };
const PLATFORMS = [
  { id: "bilibili", label: "B站" },
  { id: "douyin", label: "抖音" },
  { id: "soop", label: "SOOP" },
  { id: "pandatv", label: "PandaTV" },
];
const PLATFORM_PROXY_DEFAULT = ["soop", "pandatv"];
const PLATFORM_TRANSLATE_DEFAULT = ["soop", "pandatv"];

const QUALITIES = [
  { value: "origin", label: "原画" },
  { value: "bluray", label: "蓝光" },
  { value: "ultra", label: "超清" },
  { value: "hd", label: "高清" },
  { value: "sd", label: "标清" },
  { value: "smooth", label: "流畅" },
];
const QUALITY_CODES = QUALITIES.map(q => q.value);

/* 房间运行状态元数据：文案、样式、筛选归属统一在一处维护 */
const ROOM_STATUS_META = {
  pending: { text: "待检测", cls: "pending" },
  disabled: { text: "已暂停", cls: "disabled" },
  offline: { text: "未开播", cls: "offline" },
  live: { text: "已开播未录制", cls: "live" },
  recording: { text: "录制中", cls: "recording" },
  stopping: { text: "停止中", cls: "stopping" },
  reconnecting: { text: "重连中", cls: "reconnecting" },
  storage_low: { text: "空间不足", cls: "storage_low" },
  error: { text: "异常", cls: "error" },
  password: { text: "开播-密码", cls: "password" },
  paid: { text: "开播-付费", cls: "paid" },
  room_full: { text: "开播-人满", cls: "room_full" },
};
const STATUS_TEXT = Object.fromEntries(Object.entries(ROOM_STATUS_META).map(([k, v]) => [k, v.text]));
const STATUS_CLASS = Object.fromEntries(Object.entries(ROOM_STATUS_META).map(([k, v]) => [k, v.cls]));
const LIVE_STATUSES = new Set(["live", "password", "paid", "room_full"]);
const ALERT_STATUSES = new Set(["error", "storage_low", "password", "paid", "room_full"]);
/* 录制会话状态（Recording.status）→ 中文徽标 */
const REC_STATUS_TEXT = {
  starting: "启动中",
  recording: "录制中",
  stopping: "停止中",
  finalizing: "收尾中",
  completed: "已完成",
  interrupted: "已中断",
  failed: "失败",
};
const REC_STATUS_CLASS = {
  starting: "starting",
  recording: "recording",
  stopping: "stopping",
  finalizing: "finalizing",
  completed: "completed",
  interrupted: "interrupted",
  failed: "failed",
};

const VIEW_TITLE = { home: "概览", rooms: "直播间", remote: "远程主机", settings: "设置", files: "视频", logs: "日志" };

/* 设置字段元数据（与 api-contract.md 的 PUT 校验范围一致；前端先做友好提示，最终以后端校验为准） */
const DEFAULT_VALUES = {
  segment_minutes: 60,
  keep_ts: false,
  default_quality: "origin",
  min_free_gb: 10,
  poll_interval_secs: 300,
  detection_concurrency: 3,
  stall_timeout_secs: 45,
  reconnect_base_secs: 2,
  reconnect_max_secs: 60,
  stop_grace_secs: 15,
  recording_check_secs: 20,
  cover_refresh_minutes: 60,
  translate_enabled: false,
  translate_api_mode: "chat_completions",
  translate_base_url: "https://api.openai.com/v1",
  translate_model: "gpt-4o-mini",
  translate_timeout_secs: 60,
  translate_auth_mode: "bearer",
  translate_temperature: null,
  translate_max_tokens: 0,
  translate_use_proxy: false,
  translate_extra_headers: "",
  translate_extra_body: "",
  remote_segment_minutes: 5,
  remote_merge_minutes: 30,
  remote_heartbeat_secs: 5,
  remote_offline_failures: 6,
  remote_fallback_after_secs: 60,
  remote_default_max_recordings: 2,
  remote_default_min_free_gb: 5,
  remote_default_brutal_mbps: 50,
  remote_default_listen_port: 24443,
  remote_default_hop_start: 30000,
  remote_default_hop_end: 30100,
  remote_default_hop_interval_secs: 30,
  log_rotation: "size",
  log_max_bytes_mb: 5,
  log_max_days: 7,
  log_keep_files: 3,
};
const VALUE_KEYS = [
  "segment_minutes", "keep_ts", "default_quality", "min_free_gb", "poll_interval_secs", "detection_concurrency",
  "stall_timeout_secs", "reconnect_base_secs", "reconnect_max_secs", "stop_grace_secs", "recording_check_secs",
  "cover_refresh_minutes", "translate_enabled", "translate_api_mode", "translate_base_url", "translate_model",
  "translate_timeout_secs", "translate_auth_mode", "translate_temperature", "translate_max_tokens",
  "translate_use_proxy", "translate_extra_headers", "translate_extra_body",
  "remote_segment_minutes", "remote_merge_minutes", "remote_heartbeat_secs",
  "remote_offline_failures", "remote_fallback_after_secs",
  "remote_default_max_recordings", "remote_default_min_free_gb", "remote_default_brutal_mbps",
  "remote_default_listen_port", "remote_default_hop_start", "remote_default_hop_end",
  "remote_default_hop_interval_secs",
  "log_rotation", "log_max_bytes_mb", "log_max_days", "log_keep_files",
];
const VALUE_META = {
  log_rotation: {
    label: "日志轮转方式", code: "日志与诊断 / log_rotation", type: "select",
    options: [
      { value: "size", label: "按文件大小" },
      { value: "daily", label: "按日期" },
      { value: "both", label: "按大小和日期" },
    ],
    help: "按文件大小：写满上限即切新文件，不按天数删除；按日期：本地自然日变化时切新文件，按保留天数清理过期归档（归档槽位仍沿用内部保留值）；按大小和日期：任一满足即轮转，并同时受槽位与天数约束。",
  },
  log_max_bytes_mb: {
    label: "单个日志大小上限（MiB）", code: "日志与诊断 / log_max_bytes_mb", type: "int", min: 1, max: 1024, step: "1",
    help: "每个日志文件达到该大小时切出新文件（按 1024×1024 字节计，MiB）。仅在“按文件大小”或“按大小和日期”模式下生效，默认 5 MiB。",
  },
  log_max_days: {
    label: "日志保留天数", code: "日志与诊断 / log_max_days", type: "int", min: 1, max: 365, step: "1",
    help: "按日期模式下用于每天轮转并删除超过天数的旧归档；按大小和日期模式下用于跨日轮转并删除过期归档；按文件大小模式不显示也不使用本项。默认 7 天。",
  },
  log_keep_files: {
    label: "保留历史文件数", code: "日志与诊断 / log_keep_files", type: "int", min: 1, max: 20, step: "1",
    help: "含正在写入的文件：每个日志固定保留的槽位总数，达到数量上限后最旧的归档被覆盖删除。例如填 3 表示最多保留正在写 1 份 + 历史归档 2 份，默认 3 份；按日期模式仍沿用内部槽位上限。",
  },
  segment_minutes: {
    label: "分段时长（分钟）", code: "录制与存储 / segment_minutes", type: "int", min: 0, max: 1440, step: "1",
    help: "每录满该分钟数，FFmpeg 直接在归档目录生成下一个序号 TS；已完成分段立即无损转 MP4。0 表示全程只生成 _001.ts 一个文件；可填 0 或 1–1440 的整数分钟。",
  },
  keep_ts: {
    label: "保留 TS 原件", code: "录制与存储 / keep_ts", type: "bool",
    help: "TS 直接写入归档目录的「平台/主播/日期」下，命名如 主播名_2026-12-20_01-02-03_001.ts；每段完成后立即用 -c copy 无损转同名 .mp4 并校验。关闭此项时校验成功即删除该段 TS；开启则保留 TS 原件（约占双倍空间）。",
  },
  default_quality: {
    label: "默认画质", code: "录制与存储 / default_quality", type: "select",
    help: "新添加直播间时默认使用的画质；平台不支持或受登录限制时会自动降级并在直播间卡片提示。",
  },
  min_free_gb: {
    label: "磁盘保护阈值（GB）", code: "录制与存储 / min_free_gb", type: "float", min: 0, max: 100000, step: "any",
    help: "录像所在磁盘剩余空间低于该值时优雅停止录制并告警，空间恢复后继续值守。默认 10 GB；可填 0–100000。",
  },
  poll_interval_secs: {
    label: "检测间隔（秒）", code: "录制与存储 / poll_interval_secs", type: "int", min: 5, max: 3600, step: "1",
    help: "所有平台未开播 / 空闲直播间的全局检测间隔秒数，默认 300 秒（实际会加少量随机抖动）。可填 5–3600；录制期间不进行周期性平台复查。",
  },
  detection_concurrency: {
    label: "检测并发限制", code: "录制与存储 / detection_concurrency", type: "int", min: 1, max: 100, step: "1",
    help: "所有平台开播检测的全局并发上限，默认 3。自动周期检测、手动“立即检测”、远程托管复查与重连前复查、封面刷新解析及代理诊断共用此上限，不可绕过；FFmpeg 录制和媒体拉流不占用检测名额。可填 1–100。",
  },
  stall_timeout_secs: {
    label: "卡流超时（秒）", code: "录制与存储 / stall_timeout_secs", type: "int", min: 10, max: 600, step: "1",
    help: "录制文件在设定秒数内没有增长时判定为卡流并重连。可填 10–600。",
  },
  recording_check_secs: {
    label: "录制中检查间隔（秒）", code: "录制与存储 / recording_check_secs", type: "int", min: 5, max: 600, step: "1",
    help: "录制进行中额外进行轻量状态检查的间隔秒数。可填 5–600。",
  },
  reconnect_base_secs: {
    label: "重连基础等待（秒）", code: "录制与存储 / reconnect_base_secs", type: "int", min: 1, max: 60, step: "1",
    help: "断流后的首次重连等待秒数，之后按退避递增。可填 1–60。",
  },
  reconnect_max_secs: {
    label: "重连最大等待（秒）", code: "录制与存储 / reconnect_max_secs", type: "int", min: 1, max: 3600, step: "1",
    help: "断流重连的最长退避等待秒数，必须不小于重连基础等待。可填 1–3600。",
  },
  stop_grace_secs: {
    label: "FFmpeg 优雅停止等待（秒）", code: "录制与存储 / stop_grace_secs", type: "int", min: 3, max: 120, step: "1",
    help: "停止录制时等待 FFmpeg 优雅收尾的最长秒数，超时后强制结束。可填 3–120。",
  },
  cover_refresh_minutes: {
    label: "封面刷新间隔（分钟）", code: "封面与标题 / 封面图 / cover_refresh_minutes", type: "int", min: 1, max: 1440, step: "1",
    help: "直播开始后约 1 分钟（加随机秒）首次抽帧；之后每隔该分钟数（加随机 0–60 秒）再抽一帧替换封面，直至下播。默认 60 分钟；可填 1–1440。",
  },
  translate_enabled: {
    label: "开启直播间标题翻译", code: "封面与标题 / 翻译 / translate_enabled", type: "bool",
    help: "开启后，对下方勾选平台的直播间标题调用你配置的 OpenAI 或 OpenAI 兼容模型翻译成中文；后台会排队并逐个请求，避免并发触发限流。提示词针对韩语直播语境、网络用语、俚语、谐音和迷因做了本地化优化；失败时保留原文并稍后重试。",
  },
  translate_api_mode: {
    label: "接口协议", code: "封面与标题 / 翻译 / translate_api_mode", type: "select",
    options: [
      { value: "chat_completions", label: "Chat Completions（推荐，通用）" },
      { value: "responses", label: "Responses（OpenAI 新接口）" },
    ],
    help: "多数云端供应商与本地网关兼容 Chat Completions（POST /chat/completions）；OpenAI 新接口或只提供 Responses 的模型可选 Responses（POST /responses）。端点不可用时会自动尝试另一协议。",
  },
  translate_base_url: {
    label: "翻译服务地址（Base URL）", code: "封面与标题 / 翻译 / translate_base_url", type: "text", maxlength: 2048,
    help: "填写供应商的 OpenAI 兼容 Base URL，例如 https://api.openai.com/v1、https://api.deepseek.com/v1、https://dashscope.aliyuncs.com/compatible-mode/v1，或自建/云端网关。可填完整 /chat/completions 或 /responses 端点及查询参数（如 Azure api-version）；仅填域名会自动补 /v1。",
  },
  translate_model: {
    label: "翻译模型", code: "封面与标题 / 翻译 / translate_model", type: "text", maxlength: 256,
    help: "填写供应商实际提供的模型 ID，例如 gpt-4o-mini、deepseek-chat、qwen-plus、glm-4-flash 或你的网关模型名（当前已保存值优先，不会因升级被覆盖）。",
  },
  translate_timeout_secs: {
    label: "翻译超时（秒）", code: "封面与标题 / 翻译 / translate_timeout_secs", type: "int", min: 5, max: 300, step: "1",
    help: "单次请求的最长等待秒数，可填 5–300（云端推理模型建议 60–120）；超时不影响录制与检测，稍后自动重试。",
  },
  translate_auth_mode: {
    label: "API Key 认证方式", code: "封面与标题 / 翻译 / translate_auth_mode", type: "select",
    options: [
      { value: "bearer", label: "Authorization: Bearer（OpenAI/DeepSeek 等）" },
      { value: "api-key", label: "api-key 头（Azure OpenAI 等）" },
      { value: "x-api-key", label: "x-api-key 头（部分网关）" },
      { value: "none", label: "不发送认证头" },
    ],
    help: "按供应商要求选择。仅在下方 API Key 已填写且认证方式非“不发送”时附加对应请求头；请求头不会写入日志。",
  },
  translate_temperature: {
    label: "采样温度（可选）", code: "封面与标题 / 翻译 / translate_temperature", type: "optional_number", min: 0, max: 2, step: "0.1",
    help: "留空时不发送 temperature，兼容性最好（部分推理模型拒绝自定义温度）；可填 0–2，翻译常用 0–0.3 更稳定。",
  },
  translate_max_tokens: {
    label: "最大输出 Tokens（0=不发送）", code: "封面与标题 / 翻译 / translate_max_tokens", type: "int", min: 0, max: 32768, step: "1",
    help: "默认 0：不发送 max_tokens / max_output_tokens，由供应商默认值决定（推荐，避免推理模型思考内容耗尽预算导致空正文）。需要限制时填 16–32768；推理模型建议 ≥1024。",
  },
  translate_use_proxy: {
    label: "翻译请求走已保存的平台代理", code: "封面与标题 / 翻译 / translate_use_proxy", type: "bool",
    help: "开启后，翻译请求用上方“网络代理”中已保存的代理地址（支持 HTTP/SOCKS5）连接供应商；未配置代理时直连。仅调用境外云端模型且直连不通时需要开启。",
  },
  translate_extra_headers: {
    label: "额外请求头（可选 JSON 对象）", code: "封面与标题 / 翻译 / translate_extra_headers", type: "textarea",
    placeholder: '例如 {"HTTP-Referer":"https://example.com","X-Title":"LiveRecSync"}；留空不发送',
    help: "非敏感附加请求头，JSON 对象且值为字符串。用于 OpenRouter 统计、网关路由等。不可覆盖 Content-Type/Accept/Host/Content-Length/认证头（认证请用 API Key 与认证方式）；不要在这里填密钥。",
  },
  translate_extra_body: {
    label: "额外请求参数（可选 JSON 对象）", code: "封面与标题 / 翻译 / translate_extra_body", type: "textarea",
    placeholder: '例如 {"top_p":0.9,"max_completion_tokens":2048,"reasoning_effort":"low"}；留空不发送',
    help: "原样合并进请求体的供应商专属参数（JSON 对象），例如 top_p、presence_penalty、max_completion_tokens、reasoning_effort、chat_template_kwargs、response_format 等；不可覆盖 model/messages/input/instructions/stream。请求被 400/415/422 拒绝时客户端会自动回退到不带可选参数的最小请求。",
  },
};
Object.assign(VALUE_META, {
  remote_segment_minutes: { label: "远程 TS 分段（分钟）", code: "远程录制 / segment", type: "int", min: 1, max: 60, step: "1", help: "远程 Agent 每隔该时长保存一个 TS 分段；默认 5 分钟，修改后对新任务生效。" },
  remote_merge_minutes: { label: "本地合并阈值（分钟）", code: "远程录制 / merge", type: "int", min: 1, max: 1440, step: "1", help: "已校验 TS 在本机累计达到该媒体时长后无损合并为 MP4；默认 30 分钟，不能小于分段时长。" },
  remote_heartbeat_secs: { label: "远程心跳间隔（秒）", code: "远程录制 / heartbeat", type: "int", min: 1, max: 60, step: "1", help: "本地控制端查询每台远程 Agent 健康与系统状态的间隔；默认 5 秒。" },
  remote_offline_failures: { label: "连续失败离线阈值（次）", code: "远程录制 / offline_failures", type: "int", min: 2, max: 60, step: "1", help: "连续多少次心跳失败后标记离线；默认 6 次。判定期内新任务等待判定结束后再调度。" },
  remote_fallback_after_secs: { label: "失联后本地兜底等待（秒）", code: "远程录制 / fallback_after", type: "int", min: 30, max: 600, step: "1", help: "录制中途失联超过该时长仍不可达时切换本地录制；默认 60 秒，且不能小于离线判定周期。" },
  remote_default_max_recordings: { label: "新主机默认最大录制数", code: "远程录制 / max_recordings", type: "int", min: 1, max: 100, step: "1", help: "新增远程主机的默认并发录制名额，每台主机仍可单独修改。" },
  remote_default_min_free_gb: { label: "新主机默认最低剩余空间（GB）", code: "远程录制 / min_free_gb", type: "float", min: 0.5, max: 1000, step: "0.1", help: "远程主机磁盘余量低于该值时停止接单，录制中则收尾并转本地兜底。" },
  remote_default_brutal_mbps: { label: "默认 Brutal 带宽（Mbps）", code: "远程录制 / brutal_mbps", type: "int", min: 1, max: 10000, step: "1", help: "新主机的 Hysteria 2 Brutal 带宽上限，双端同时写入。" },
  remote_default_listen_port: { label: "默认 Hysteria 监听端口（UDP）", code: "远程录制 / listen_port", type: "int", min: 1024, max: 65535, step: "1", help: "不能落在端口跳跃范围内。" },
  remote_default_hop_start: { label: "默认端口跳跃起点", code: "远程录制 / hop_start", type: "int", min: 1024, max: 65535, step: "1", help: "云安全组需放行整个 UDP 范围。" },
  remote_default_hop_end: { label: "默认端口跳跃终点", code: "远程录制 / hop_end", type: "int", min: 1024, max: 65535, step: "1", help: "跳跃范围最多 1024 个端口。" },
  remote_default_hop_interval_secs: { label: "默认端口跳跃间隔（秒）", code: "远程录制 / hop_interval", type: "int", min: 5, max: 300, step: "1", help: "Hysteria 2 客户端切换跳跃端口的间隔。" },
});

const SETTINGS_BOXES = [
  { title: "录制与分段", fields: ["segment_minutes", "keep_ts", "default_quality"] },
  { title: "磁盘保护与检测", fields: ["min_free_gb", "poll_interval_secs", "detection_concurrency", "stall_timeout_secs", "recording_check_secs"] },
  { title: "重连与停止", fields: ["reconnect_base_secs", "reconnect_max_secs", "stop_grace_secs"] },
];

const SECRET_KEYS = ["douyin_cookie", "bilibili_cookie", "soop_cookie", "soop_username", "soop_password", "pandatv_cookie", "platform_proxy_url", "translate_api_key"];
const SECRET_META = {
  douyin_cookie: {
    label: "抖音 Cookie", code: "平台账号 / douyin_cookie", kind: "cookie",
    placeholder: "粘贴抖音 Cookie（未配置）",
    help: "手动粘贴抖音 Cookie；用于需要登录或风控校验的直播间。",
  },
  bilibili_cookie: {
    label: "B站 Cookie", code: "平台账号 / bilibili_cookie", kind: "cookie",
    placeholder: "粘贴 B站 Cookie（未配置）",
    help: "手动粘贴 B站 Cookie（如 SESSDATA 等）；高画质或受限直播间需要登录。",
  },
  soop_cookie: {
    label: "SOOP Cookie", code: "平台账号 / soop_cookie", kind: "cookie",
    placeholder: "粘贴 SOOP Cookie（未配置）",
    help: "可手动填写；使用账号密码自动登录成功或 Cookie 失效时，应用会获取新 Cookie 并回写保存。",
  },
  soop_username: {
    label: "SOOP 账号", code: "平台账号 / soop_username", kind: "text",
    placeholder: "输入 SOOP 账号（未配置）",
    help: "用于 SOOP 自动登录；与密码一起配置后生效，登录成功会自动回写 Cookie。",
  },
  soop_password: {
    label: "SOOP 密码", code: "平台账号 / soop_password", kind: "password",
    placeholder: "输入 SOOP 密码（未配置）",
    help: "仅用于 SOOP 自动登录；本地加密保存，界面不回显明文，也不会写入日志。",
  },
  pandatv_cookie: {
    label: "PandaTV Cookie", code: "平台账号 / pandatv_cookie", kind: "cookie",
    placeholder: "粘贴 PandaTV Cookie（未配置）",
    help: "手动粘贴 PandaTV Cookie；仅用于需要登录的直播间。",
  },
  platform_proxy_url: {
    label: "平台请求代理地址", code: "网络代理 / platform_proxy_url", kind: "password",
    placeholder: "未配置，例如 http://127.0.0.1:7890 或 socks5://127.0.0.1:1080",
    help: "只代理下方勾选平台的 API/元数据请求（开播检测、取流地址解析等）。直播流由 FFmpeg 直连 CDN，不经过此代理。支持 http:// 与 socks5:// 地址（可含账号密码）；留空表示不使用代理。",
  },
  translate_api_key: {
    label: "翻译服务 API Key", code: "封面与标题 / 翻译 / translate_api_key", kind: "password",
    placeholder: "未配置；填写云端供应商的 API Key（本地无认证服务可留空）",
    help: "填写 OpenAI、DeepSeek、通义千问等供应商的 API Key，或本地网关的任意 Key。按上方“认证方式”发送，加密保存、不回显、不写日志。",
  },
};

/* ------------------------------ 运行状态 ------------------------------ */

const state = {
  view: "",
  health: null,
  healthError: "",
  stateRevision: 0,
  remoteRevision: 0,
  loading: { health: false, rooms: false, remote: false, logs: false },
  refreshPending: { health: false, remote: false, remoteForce: false, logs: false },
  remotePending: false,
  logLastError: "",
  rooms: [],
  roomsLoaded: false,
  roomsError: "",
  roomsPending: false,
  roomStableStatus: {},
  roomBusy: new Set(),
  roomFilter: "",
  roomPlatform: "",
  roomMode: "",
  platSig: "",
  platforms: PLATFORMS.map(p => ({ id: p.id, label: p.label })),
  adding: false,
  engineBusy: false,
  engineAction: "",
  recBusy: new Set(),
  system: null,
  filesPath: "",
  filesData: null,
  filesError: "",
  pendingFilesPath: null,
  pendingFilesRoot: null,
  filesRoot: "",
  playerRoot: "",
  storage: null,
  storageError: "",
  storageBusy: false,
  onboarding: null,
  onboardingBusy: false,
  onboardingDirBusy: false,
  onboardingError: "",
  onboardingNotice: "",
  proxyTestBusy: false,
  proxyTestResult: null,
  proxyTestError: "",
  translateTestBusy: false,
  translateTestResult: null,
  translateTestError: "",
  coverClearBusy: false,
  logTarget: "app",
  logSig: "",
  logStick: true,
  logPanes: [],
  logPaneSeq: 0,
  playerEntry: null,
  lastFocus: null,
  lrLastFocus: null,
  remoteHosts: [],
  remoteTotals: {},
  remoteDefaults: null,
  remoteFeatureEnabled: false,
  localHysteria: null,
  localHysteriaBusy: false,
  remoteOnboardingBusy: false,
  remoteLoaded: false,
  remoteError: "",
  remoteBusy: new Set(),
  dismissedRemoteWarnings: {},
  localHysteriaResetBusy: false,
  localHysteriaCheckedAt: 0,
  localHysteriaCheckResult: "",
  remoteLogHostId: "",
  remoteLogLines: [],
};
const settingsState = {
  data: null,
  loaded: false,
  error: "",
  group: "record",
  subgroup: "cover",
  dirty: false,
  saving: false,
  clear: new Set(),
};

/* 轮询序号：旧请求晚到时丢弃，避免旧数据覆盖新数据 */
let healthSeq = 0, roomsSeq = 0, logsSeq = 0, filesSeq = 0, settingsSeq = 0, systemSeq = 0;

/* ------------------------------ 基础工具 ------------------------------ */

function esc(s) {
  return String(s == null ? "" : s).replace(/[&<>"']/g, c => (
    { "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;", "'": "&#39;" }[c]
  ));
}

/* 内容没变就不重写 innerHTML：轮询时避免打断焦点、下拉框与滚动位置 */
const HTML_CACHE = new WeakMap();
function setHtml(el, html) {
  if (!el) return false;
  if (HTML_CACHE.get(el) === html) return false;
  HTML_CACHE.set(el, html);
  el.innerHTML = html;
  return true;
}

let notificationsUi = null;

function toast(msg, isErr, lowOpts) {
  const text = String(msg == null ? "" : msg);
  if (notificationsUi) {
    if (isErr) notificationsUi.showActionError(text);
    else notificationsUi.pushLow(Object.assign({ title: "操作完成", source: "直播录传" }, lowOpts && typeof lowOpts === "object" ? lowOpts : {}, { message: text }));
    return;
  }
  const wrap = $("#toasts");
  if (!wrap) return;
  while (wrap.children.length >= 5) wrap.removeChild(wrap.firstChild);
  const el = document.createElement("div");
  el.className = "toast" + (isErr ? " err" : "");
  el.textContent = text;
  wrap.appendChild(el);
  setTimeout(() => { if (el.parentNode) el.parentNode.removeChild(el); }, isErr ? 6000 : 3000);
}

function fmtSize(n) {
  if (n == null || n === "") return "—";
  let v = Number(n);
  if (!isFinite(v)) return "—";
  if (v < 0) v = 0;
  const u = ["B", "KB", "MB", "GB", "TB", "PB"];
  let i = 0;
  while (v >= 1024 && i < u.length - 1) { v /= 1024; i++; }
  return (i ? v.toFixed(1) : Math.round(v)) + " " + u[i];
}

function fmtTime(ts) {
  if (ts == null || ts === "" || Number(ts) === 0) return "—";
  let n = Number(ts);
  if (!isFinite(n)) return "—";
  const d = new Date(n < 1e12 ? n * 1000 : n);
  if (isNaN(d.getTime())) return "—";
  const p = x => String(x).padStart(2, "0");
  return d.getFullYear() + "-" + p(d.getMonth() + 1) + "-" + p(d.getDate()) + " " +
    p(d.getHours()) + ":" + p(d.getMinutes()) + ":" + p(d.getSeconds());
}

/* 中文时长（运行时长、日志年龄等提示） */
function fmtDur(sec) {
  let s = Math.max(0, Math.floor(Number(sec) || 0));
  const h = Math.floor(s / 3600), m = Math.floor((s % 3600) / 60), r = s % 60;
  return (h ? h + "小时" : "") + (h || m ? m + "分" : "") + r + "秒";
}

/* 时钟式时长（录制时长、历史时长）：HH:MM:SS */
function fmtClock(sec) {
  let s = Math.max(0, Math.floor(Number(sec) || 0));
  const h = Math.floor(s / 3600), m = Math.floor((s % 3600) / 60), r = s % 60;
  const p = x => String(x).padStart(2, "0");
  return p(h) + ":" + p(m) + ":" + p(r);
}

function fmtPercent(n) {
  const v = Number(n);
  if (!isFinite(v)) return "—";
  return v.toFixed(1) + "%";
}

/* 仅接受 http(s)、协议相对、站内绝对路径或位图 data URL，拒绝其它协议 */
function safeImgUrl(raw) {
  const u = String(raw == null ? "" : raw).trim();
  if (!u) return "";
  if (/^https?:\/\//i.test(u) || /^\/\//.test(u)) return u;
  if (/^\/(?!\/)/.test(u) || /^static\//.test(u)) return u;
  if (/^api\/covers\/[0-9]+(\?v=[0-9]+)?$/.test(u)) return u;
  if (/^data:image\/(png|jpe?g|gif|webp);base64,/i.test(u)) return u;
  return "";
}

function platformLabel(id) {
  const key = String(id == null ? "" : id);
  if (!key) return "直播";
  const found = (state.platforms || []).find(p => p.id === key);
  if (found && found.label) return found.label;
  return PLATFORM_LABELS[key] || key;
}

function qualityLabel(code) {
  const q = QUALITIES.find(x => x.value === code);
  return q ? q.label : String(code || "");
}

function qualityOptionsHtml(selected) {
  return QUALITIES.map(q => (
    '<option value="' + esc(q.value) + '"' + (q.value === selected ? " selected" : "") + ">" + esc(q.label) + "</option>"
  )).join("");
}

function entryExt(e) {
  let ext = String((e && e.ext) || "").trim().toLowerCase().replace(/^\./, "");
  if (ext) return ext;
  const n = String((e && e.name) || "");
  const i = n.lastIndexOf(".");
  return i >= 0 ? n.slice(i + 1).toLowerCase() : "";
}

/* ------------------------------ API 封装 ------------------------------ */

function httpErrorText(status) {
  if (status === 401) return "未登录或登录已过期，请从飞牛桌面重新打开应用";
  if (status === 403) return "没有权限执行此操作，请确认使用管理员账号";
  if (status === 404) return "请求的资源不存在（HTTP 404）";
  if (status === 409) return "当前状态不允许此操作（HTTP 409）";
  if (status === 429) return "操作过于频繁，请稍后再试";
  if (status >= 500) return "服务暂时不可用（HTTP " + status + "）";
  return "请求失败（HTTP " + status + "）";
}

async function api(method, path, body, opts) {
  const opt = {
    method: method,
    headers: { "Accept": "application/json" },
    credentials: "same-origin",
    cache: "no-store",
  };
  if (body !== undefined && body !== null) {
    opt.headers["Content-Type"] = "application/json";
    opt.body = JSON.stringify(body);
  }
  const ctrl = typeof AbortController === "function" ? new AbortController() : null;
  let timer = null;
  if (ctrl) {
    opt.signal = ctrl.signal;
    const timeoutMs = (opts && typeof opts.timeoutMs === "number" && opts.timeoutMs > 0) ? opts.timeoutMs : 20000;
    timer = setTimeout(() => { try { ctrl.abort(); } catch (e) {} }, timeoutMs);
  }
  let res;
  try {
    res = await fetch(path, opt);
  } catch (e) {
    if (e && e.name === "AbortError") throw new Error("请求超时，请稍后重试");
    throw new Error("无法连接录制服务，请检查网络后重试");
  } finally {
    if (timer) clearTimeout(timer);
  }
  let raw = "";
  try { raw = await res.text(); } catch (e) { raw = ""; }
  let data = null;
  if (raw) { try { data = JSON.parse(raw); } catch (e) { data = null; } }
  if (!res.ok || (data && data.ok === false)) {
    const msg = (data && data.error) ? String(data.error) : httpErrorText(res.status);
    const err = new Error(msg);
    err.status = res.status;
    err.code = data && data.code;
    err.data = data;
    throw err;
  }
  if (data === null) {
    if (raw) throw new Error("服务返回了无法解析的数据");
    return {};
  }
  return data;
}

/* ------------------------------ 飞牛宿主适配（可选，SDK 缺失时静默降级） ------------------------------ */

const HOST = { sdk: null, title: "", pending: null };

/* 缓存初始化中的 Promise：页面启动时主题探测与标题设置会并发调用，避免重复 new TrimApp()/ready() */
function hostSdk() {
  if (HOST.sdk) return HOST.sdk;
  if (typeof window.TrimApp !== "function") return Promise.resolve(null);
  if (!HOST.pending) {
    HOST.pending = (async () => {
      try {
        const sdk = new window.TrimApp();
        if (sdk && typeof sdk.ready === "function") await sdk.ready();
        HOST.sdk = sdk || null;
      } catch (e) {
        HOST.sdk = null;
      } finally {
        HOST.pending = null;
      }
      return HOST.sdk;
    })();
  }
  return HOST.pending;
}

function applyTheme(theme) {
  const root = document.documentElement;
  if (theme === "dark" || theme === "light") root.setAttribute("data-theme", theme);
  else root.removeAttribute("data-theme");
}

async function initHost() {
  const sdk = await hostSdk();
  if (!sdk) return;
  try {
    const cfg = (typeof sdk.getPlatformConfig === "function" ? await sdk.getPlatformConfig() : null) || {};
    applyTheme(cfg.theme);
    if (cfg.language) document.documentElement.lang = String(cfg.language);
  } catch (e) { /* SDK 不可用时保持默认浅色主题 */ }
  try {
    if (sdk.isStandaloneWeb !== true && typeof sdk.$on === "function") {
      await sdk.$on("os/theme", t => applyTheme(t));
    }
  } catch (e) { /* 宿主未提供主题事件时忽略 */ }
}

async function hostSetTitle(view) {
  const text = "直播录传 · " + (VIEW_TITLE[view] || "");
  document.title = text;
  if (HOST.title === text) return;
  const sdk = await hostSdk();
  if (!sdk || typeof sdk.setTitle !== "function") return;
  HOST.title = text;
  try { await sdk.setTitle(text); } catch (e) {}
}

/* ------------------------------ 顶部栏 / 视图切换 / 轮询 ------------------------------ */

function syncSticky() {
  const root = document.documentElement;
  const tb = $(".topbar");
  if (tb && tb.offsetHeight) root.style.setProperty("--topbar-h", tb.offsetHeight + "px");
}

function discardSettingsDraft() {
  settingsSeq++;
  settingsState.data = null;
  settingsState.loaded = false;
  settingsState.dirty = false;
  settingsState.clear = new Set();
  settingsState.error = "";
  const hint = $("#settingsDirtyHint");
  if (hint) hint.hidden = true;
  const btn = $("#btnSaveSettings");
  if (btn) { btn.disabled = true; btn.textContent = "保存修改"; }
  const err = $("#settingsError");
  if (err) { err.hidden = true; err.textContent = ""; }
  const form = $("#settingsForm");
  if (form) form.innerHTML = '<div class="settings-box"><div class="empty">正在加载设置…</div></div>';
}

function switchView(name, opts) {
  opts = opts || {};
  if (!VIEW_TITLE[name]) name = "home";
  if (name === state.view && !opts.initial) return true;
  if (state.view === "settings" && name !== "settings" && settingsState.dirty) {
    if (!confirm("设置尚未保存，离开后已填写的内容将丢失。确定离开吗？")) return false;
    discardSettingsDraft();
  }
  if (state.view === "logs" && name !== "logs") logPage.onLeaveLogs();
  if (name !== "files") closePlayer();
  if (name !== "rooms") closeAddRoomModal();
  state.view = name;
  $$(".tab").forEach(b => b.classList.toggle("active", b.dataset.view === name));
  $$(".view").forEach(v => v.classList.toggle("active", v.id === "view-" + name));
  syncSticky();
  hostSetTitle(name);
  enterView(name);
  return true;
}

function enterView(name) {
  if (name === "home") {
    loadHealth().catch(() => {});
    if (!state.roomsLoaded || state.roomsError) loadRooms().catch(() => {});
  } else if (name === "rooms") {
    loadHealth().catch(() => {});
    loadRooms().catch(() => {});
  } else if (name === "remote") {
    loadRemoteHosts({ toastError: false });
  } else if (name === "settings") {
    loadSettings({ toastError: false }).catch(() => {});
    loadSystemInfo();
  } else if (name === "files") {
    const target = state.pendingFilesPath !== null ? state.pendingFilesPath : "";
    const root = state.pendingFilesRoot !== null ? state.pendingFilesRoot : "";
    state.pendingFilesPath = null;
    state.pendingFilesRoot = null;
    loadFiles(target, { toastError: false, root: root });
  } else if (name === "logs") {
    syncLogSelect();
    ensureLogPanes();
    state.logPanes.forEach(p => { p.stick = true; });
    state.logStick = true;
    updateLogAutoHint();
    logPage.onEnterLogs();
    loadLogs({ toastError: false });
    if (!state.rooms.length) loadRooms().then(() => { syncLogSelect(); }).catch(() => {});
  }
}

async function refreshCurrent(opts) {
  const manual = !!(opts && opts.manual);
  if (state.view === "home") {
    const roomsRetry = loadRooms().catch(e => { if (manual && state.roomsError) toast(e.message, true); });
    try { await loadHealth({ manual }); } catch (e) { if (manual) toast(e.message, true); }
    await roomsRetry;
  } else if (state.view === "rooms") {
    const p1 = loadHealth({ manual }).catch(e => { if (manual) toast(e.message, true); });
    const p2 = loadRooms().catch(e => { if (manual) toast(e.message, true); });
    await Promise.all([p1, p2]);
  } else if (state.view === "remote") {
    await loadRemoteHosts({ toastError: manual, manual: manual });
  } else if (state.view === "settings") {
    if (settingsState.dirty && settingsState.loaded) {
      if (!confirm("刷新将丢弃尚未保存的设置修改，确定继续吗？")) return;
      discardSettingsDraft();
    }
    await loadSettings({ toastError: manual });
    loadSystemInfo();
  } else if (state.view === "files") {
    await loadFiles(state.filesPath, { toastError: manual });
  } else if (state.view === "logs") {
    syncLogSelect();
    await loadLogs({ toastError: manual });
    loadRooms().then(() => { syncLogSelect(); }).catch(() => {});
  }
}

function pollTick() {
  if (document.hidden) return;
  if (state.view === "home") {
    loadHealth().catch(() => {});
  } else if (state.view === "rooms") {
    loadRooms().catch(() => {});
    loadHealth().catch(() => {});
  } else if (state.view === "remote") {
    if ((!$("#lrModalRoot") || !$("#lrModalRoot").innerHTML) && !state.localHysteriaBusy && !state.localHysteriaResetBusy) loadRemoteHosts().catch(() => {});
  }
}

function logTick() {
  logPage.tick();
}

/* ------------------------------ 概览：告警 / 健康状态 ------------------------------ */

function setPill(kind, text) {
  const pill = $("#enginePill");
  if (pill) pill.className = "pill " + kind;
  const t = $("#engineText");
  if (t) t.textContent = text;
}

function buildAlertItems(forRooms) {
  const items = [];
  if (state.healthError) {
    items.push({ level: "bad", html: "<b>无法连接录制服务。</b>" + esc(state.healthError) });
  }
  if (state.roomsError) {
    items.push({ level: "bad", html: "<b>直播间列表刷新失败：</b>" + esc(state.roomsError) });
  }
  const h = state.health;
  if (!h || state.healthError) return items;
  const eng = h.engine || {};
  const ff = eng.ffmpeg || {};
  const disk = h.disk || {};
  const flags = h.flags || {};
  const rooms = h.rooms || {};
  if (!eng.running && !eng.paused) {
    items.push({ level: "warn", html: "<b>录制值守尚未就绪。</b>自动检测与录制暂不可用，请稍候；若长时间无变化，请重新打开应用。" });
  }
  if (eng.paused || flags.engine_paused) {
    items.push({ level: "warn", html: "<b>录制引擎已停止。</b>自动检测与新录制已停止，正在进行的录制已优雅停止。点击概览中的「启动引擎」可重新启动。" });
  }
  if (!ff.available || flags.ffmpeg_missing) {
    items.push({ level: "bad", html: "<b>未找到可用的 FFmpeg。</b>无法启动录制，请在 NAS 上安装 FFmpeg 或检查应用运行环境。" });
  }
  if (disk.low || flags.disk_low) {
    items.push({
      level: "bad",
      html: "<b>录像磁盘空间不足。</b>剩余 " + esc(fmtSize(disk.free_bytes)) + "，低于保护阈值 " +
        esc(fmtSize(disk.threshold_bytes)) + "；录制已停止，空间恢复后会自动继续值守。",
    });
  }
  if ((Number(rooms.error) || 0) > 0 || flags.has_errors) {
    const n = Number(rooms.error) || 0;
    items.push({
      level: "warn",
      html: n > 0
        ? "有 <b>" + esc(String(n)) + "</b> 个直播间处于异常状态，请到「直播间」查看错误信息。"
        : "部分直播间处于异常状态，请到「直播间」查看错误信息。",
    });
  }
  if (!forRooms && (Number(rooms.total) || 0) === 0) {
    items.push({ level: "info", html: "还没有添加直播间，去「直播间」页添加第一条地址。" });
  }
  return items;
}

function renderAlerts() {
  const toHtml = list => list.map(it => '<div class="alert ' + esc(it.level) + '">' + it.html + "</div>").join("");
  setHtml($("#alerts"), toHtml(buildAlertItems(false)));
  setHtml($("#roomAlerts"), toHtml(buildAlertItems(true)));
}

function updateEngineButton(eng) {
  eng = eng || {};
  const paused = !!eng.paused;
  const running = !!eng.running;
  const active = running && !paused;
  const busy = !!state.engineBusy;
  const act = state.engineAction || "";
  const startBtn = $("#btnEngineStart");
  const restartBtn = $("#btnEngineRestart");
  const stopBtn = $("#btnEngineStop");
  if (startBtn) {
    if (busy && act === "start") startBtn.textContent = "启动中…";
    else if (active) startBtn.textContent = "已启动";
    else startBtn.textContent = "启动引擎";
    startBtn.disabled = busy || !running || active;
    startBtn.className = active ? "btn sm engine-started" : "btn sm";
    startBtn.title = active ? "录制引擎已启动" : (running ? "启动录制引擎，恢复自动检测与录制" : "录制服务尚未就绪");
  }
  if (restartBtn) {
    restartBtn.textContent = (busy && act === "restart") ? "重启中…" : "重启引擎";
    restartBtn.disabled = busy || !running || !active;
    restartBtn.title = active ? "停止所有录制任务并等待收尾，然后重新启动引擎" : "引擎停止时请使用启动引擎";
  }
  if (stopBtn) {
    stopBtn.textContent = (busy && act === "stop") ? "停止中…" : "停止引擎";
    stopBtn.disabled = busy || !running || !active;
    stopBtn.title = active ? "停止所有录制任务，并停止自动检测与录制" : "录制引擎已停止";
  }
}

function renderHealthError() {
  setPill("bad", "连接失败");
  if (!state.health) {
    const es = $("#cEngineState");
    if (es) es.textContent = "—";
    const esub = $("#cEngineSub");
    if (esub) esub.textContent = "无法连接录制服务";
    updateEngineButton({});
  }
  renderAlerts();
}

function renderHealth(h) {
  const eng = h.engine || {};
  const ff = eng.ffmpeg || {};
  const disk = h.disk || {};
  const rooms = h.rooms || {};
  const flags = h.flags || {};
  const paused = !!eng.paused;
  const running = !!eng.running;
  let pillKind, pillText;
  if (paused) { pillKind = "warn"; pillText = "已停止"; }
  else if (running) { pillKind = "ok"; pillText = "值守中"; }
  else { pillKind = "warn"; pillText = "启动中"; }
  setPill(pillKind, pillText);

  const ver = $("#appVersion");
  if (ver) ver.textContent = h.version ? "v" + String(h.version) : "";

  /* 录制引擎卡 */
  const es = $("#cEngineState");
  if (es) {
    es.textContent = pillText;
    es.style.color = paused ? "var(--warn)" : (running ? "var(--ok)" : "var(--muted)");
  }
  const esub = $("#cEngineSub");
  if (esub) {
    const up = fmtDur(h.uptime_s);
    esub.textContent = paused
      ? "录制引擎已停止 · 所有录制任务已停止"
      : (running ? "录制引擎已启动 · 已运行 " + up : "正在初始化录制引擎 · 已运行 " + up);
  }
  updateEngineButton(eng);

  /* 概览第二卡：远程功能开启后改为远程主机摘要，否则保持 FFmpeg 信息 */
  const remoteOn = state.remoteFeatureEnabled === true;
  const cardTitle = $("#cFfmpegTitle");
  if (cardTitle) cardTitle.textContent = remoteOn ? "远程主机" : "FFmpeg";
  const fs = $("#cFfmpegState");
  if (remoteOn) {
    const allHosts = state.remoteHosts || [];
    const onlineHosts = allHosts.filter(x => x && x.status === "online");
    if (fs) {
      fs.textContent = onlineHosts.length ? ("在线 " + onlineHosts.length + " / " + allHosts.length + " 台") : "暂无在线远程主机";
      fs.style.color = onlineHosts.length ? "var(--ok)" : "var(--warn)";
    }
    const lines = onlineHosts.slice(0, 2).map(host => {
      const m = host.metrics || {};
      const memPct = Number(m.mem_total_bytes) > 0 ? Number(m.mem_used_bytes) / Number(m.mem_total_bytes) * 100 : 0;
      const diskPct = Number(m.disk_total_bytes) > 0 ? Number(m.disk_used_bytes) / Number(m.disk_total_bytes) * 100 : 0;
      return '<div class="remote-overview-row">' +
        '<div class="remote-overview-line1"><b title="' + esc(String(host.name || "远程主机")) + '">' + esc(String(host.name || "远程主机")) + "</b>" +
          '<span class="remote-overview-stat">CPU ' + esc(fmtPercent(m.cpu_percent)) + "</span>" +
          '<span class="remote-overview-stat">内存 ' + esc(fmtPercent(memPct)) + "</span>" +
          '<span class="remote-overview-stat">磁盘 ' + esc(fmtPercent(diskPct)) + "</span></div>" +
        '<div class="remote-overview-line2">' +
          '<span class="remote-overview-up">↑ 上行 ' + esc(fmtBps(m.net_tx_bps)) + "</span>" +
          '<span class="remote-overview-down">↓ 下行 ' + esc(fmtBps(m.net_rx_bps)) + "</span></div></div>";
    }).join("");
    setHtml($("#cFfmpegSub"), (lines || '<div class="muted">暂无在线远程主机</div>') + '<div class="remote-overview-hint">详情请点击查看</div>');
    const ffCard = fs ? fs.closest(".card") : null;
    if (ffCard) {
      ffCard.classList.add("clickable-remote-card");
      ffCard.setAttribute("role", "button");
      ffCard.setAttribute("tabindex", "0");
      ffCard.setAttribute("aria-label", "查看远程主机详情");
    }
  } else {
    const avail = ff.available === true;
    if (fs) {
      fs.textContent = avail ? (ff.version ? String(ff.version) : "可用") : "未找到";
      fs.style.color = avail ? "var(--ok)" : "var(--bad)";
    }
    const ffPath = ff.path ? String(ff.path) : "";
    setHtml($("#cFfmpegSub"), avail
      ? '路径：<span class="mono">' + esc(ffPath || "—") + '</span><div class="path">ffprobe：' +
        (ff.ffprobe_available ? "可用" : "不可用") + "</div>"
      : '未检测到可用的 FFmpeg，录制功能不可用' + (ffPath ? '（路径：<span class="mono">' + esc(ffPath) + "</span>）" : ""));
    const ffCard = fs ? fs.closest(".card") : null;
    if (ffCard) {
      ffCard.classList.remove("clickable-remote-card");
      ffCard.removeAttribute("role");
      ffCard.removeAttribute("tabindex");
      ffCard.removeAttribute("aria-label");
    }
  }

  /* 剩余空间卡 */
  const low = !!(disk.low || flags.disk_low);
  const ds = $("#cDiskState");
  if (ds) {
    ds.textContent = fmtSize(disk.free_bytes);
    ds.style.color = low ? "var(--bad)" : "";
  }
  const recDir = String(eng.recordings_dir || (state.system && state.system.recordings_dir) || "");
  let diskSub = "可用 " + esc(fmtSize(disk.free_bytes)) + " / 总量 " + esc(fmtSize(disk.total_bytes)) +
    " · 空闲 " + esc(fmtPercent(disk.percent_free));
  diskSub += '<div class="path">保护阈值 ' + esc(fmtSize(disk.threshold_bytes)) +
    (low ? ' <b style="color:var(--bad)">已低于阈值</b>' : "") + "</div>";
  if (recDir) diskSub += '<div class="path" title="' + esc(recDir) + '">录像目录：' + esc(recDir) + "</div>";
  setHtml($("#cDiskSub"), diskSub);

  /* 直播间统计卡 */
  const rs = $("#cRoomsState");
  if (rs) rs.textContent = String(Number(rooms.total) || 0) + " 个";
  const rsub = $("#cRoomsSub");
  if (rsub) {
    const totalRecording = Number(rooms.recording) || 0;
    const remoteRecording = Number(rooms.remote_recording) || 0;
    const localRecording = Number(rooms.local_recording);
    const localCount = isFinite(localRecording) ? localRecording : Math.max(0, totalRecording - remoteRecording);
    rsub.innerHTML = "录制中 " + totalRecording +
      " · 开播 " + (Number(rooms.live) || 0) +
      " · 未开播 " + (Number(rooms.offline) || 0) +
      " · 异常 " + (Number(rooms.error) || 0) +
      " · 已启用 " + (Number(rooms.enabled) || 0) +
      '<div class="room-rec-split">本地录制中 ' + esc(String(localCount)) + " 个 · 远程录制中 " + esc(String(remoteRecording)) + " 个</div>";
  }

  renderHomeLists(h);
  renderAlerts();
  applySystemInfo();
  syncSticky();
}

async function loadHealth(opts) {
  if (state.loading.health) {
    if (opts && opts.manual) state.refreshPending.health = true;
    return state.health;
  }
  state.loading.health = true;
  const seq = ++healthSeq;
  try {
    const h = await api("GET", "api/health");
    if (seq !== healthSeq) return state.health;
    if (!h || typeof h !== "object") throw new Error("健康检查响应格式异常");
    const rev = Number(h.state_revision || 0);
    if (rev && rev < state.stateRevision) return state.health;
    if (rev) state.stateRevision = Math.max(state.stateRevision, rev);
    state.health = h;
    state.healthError = "";
    if (!state.remoteLoaded || state.remoteFeatureEnabled || state.view === "remote") {
      try {
        const rd = await api("GET", "api/remote-hosts", undefined, { timeoutMs: 20000 });
        if (seq !== healthSeq) return state.health;
        state.remoteFeatureEnabled = rd.feature_enabled === true;
        state.remoteHosts = Array.isArray(rd.hosts) ? rd.hosts : [];
        state.remoteTotals = rd.totals || {};
        state.remoteDefaults = rd.defaults || state.remoteDefaults;
        state.remoteLoaded = true;
      } catch (e) {
        // 概览健康检查不因远程摘要请求失败而整体失败
      }
    }
    renderHealth(h);
    return h;
  } catch (e) {
    if (seq !== healthSeq) return null;
    state.healthError = (e && e.message) ? e.message : "请求失败";
    renderHealthError();
    throw e;
  } finally {
    state.loading.health = false;
    if (state.refreshPending.health) {
      state.refreshPending.health = false;
      setTimeout(() => { loadHealth().catch(() => {}); }, 0);
    }
  }
}

/* ------------------------------ 概览：录制列表 ------------------------------ */

function findRoom(id) {
  return (state.rooms || []).find(r => String(r.id) === String(id)) || null;
}

function roomName(room) {
  if (!room) return "";
  const alias = String(room.alias || "").trim();
  if (alias) return alias;
  const anchor = String(room.anchor_name || "").trim();
  if (anchor) return anchor;
  const plat = platformLabel(room.platform);
  const key = String(room.room_key || "").trim();
  return (plat + (key ? " " + key : "")).trim() || "未命名直播间";
}

function recordingName(rec, room) {
  if (room) {
    const n = roomName(room);
    if (n) return n;
  }
  const dn = String(rec.display_name || "").trim();
  if (dn) return dn;
  const an = String(rec.anchor_name || "").trim();
  if (an) return an;
  const ti = String(rec.title || "").trim();
  if (ti) return ti;
  return platformLabel(rec.platform) + " 直播间" + (rec.room_id != null ? " " + rec.room_id : "");
}

function recordingsRoot() {
  const eng = (state.health && state.health.engine) || {};
  const sys = state.system || {};
  return String(eng.default_recordings_dir || eng.recordings_dir || sys.recordings_dir || "").replace(/\\/g, "/").replace(/\/+$/, "");
}

/* 某条录像所在的根目录：优先记录自身 root_dir（旧版本记录为空则用默认共享目录） */
function recordingRoot(rec) {
  if (rec && rec.root_dir) return String(rec.root_dir).replace(/\\/g, "/").replace(/\/+$/, "");
  return recordingsRoot();
}

/* 把后端给出的绝对路径映射为录像库内的相对路径；不在录像根内返回 null。
   仅用于定位「打开目录 / 播放」时向 /api/videos 查询，绝不把绝对路径直接交给内容接口。 */
function relUnderRoot(abs, allowRelative, rootOverride) {
  const root = String(rootOverride || recordingsRoot()).replace(/\\/g, "/").replace(/\/+$/, "");
  let p = String(abs == null ? "" : abs).replace(/\\/g, "/").trim();
  if (!p) return null;
  let rel;
  if (p.charAt(0) === "/") {
    if (!root) return null;
    p = p.replace(/\/{2,}/g, "/").replace(/\/+$/, "");
    if (p === root) return "";
    if (p.indexOf(root + "/") !== 0) return null;
    rel = p.slice(root.length + 1);
  } else if (allowRelative) {
    rel = p;
  } else {
    return null;
  }
  const parts = rel.split("/").filter(seg => seg !== "");
  if (parts.some(seg => seg === "." || seg === "..")) return null;
  return parts.join("/");
}

/* 可播放的 MP4 相对路径：只认 path 与 files[].mp4_path，且必须在录像根内 */
function recordingRelFile(rec) {
  if (!rec) return null;
  const cands = [];
  if (rec.path) cands.push(rec.path);
  if (Array.isArray(rec.files)) {
    rec.files.forEach(f => { if (f && f.mp4_path) cands.push(f.mp4_path); });
  }
  for (let i = 0; i < cands.length; i++) {
    const rel = relUnderRoot(cands[i], false, recordingRoot(rec));
    if (rel && /\.mp4$/i.test(rel)) return rel;
  }
  return null;
}

/* 录像所在目录的相对路径（优先 archive_dir），无法定位返回 null */
function recordingRelDir(rec) {
  if (!rec) return null;
  if (rec.archive_dir) {
    const arch = relUnderRoot(rec.archive_dir, true, recordingRoot(rec));
    if (arch !== null) return arch;
  }
  const rel = recordingRelFile(rec);
  if (rel) {
    const i = rel.lastIndexOf("/");
    return i >= 0 ? rel.slice(0, i) : "";
  }
  if (rec.path) {
    const rp = relUnderRoot(rec.path, false, recordingRoot(rec));
    if (rp) {
      const i = rp.lastIndexOf("/");
      return i >= 0 ? rp.slice(0, i) : "";
    }
  }
  return null;
}

const recordingsUi = createRecordingsUi({
  state, esc, fmtTime, fmtSize, fmtClock, platformLabel, findRoom, recordingName,
  safeImgUrl, recordingRelFile, recordingRelDir, REC_STATUS_TEXT, REC_STATUS_CLASS,
});
const groupHistory = (...args) => recordingsUi.groupHistory(...args);
const historyGroupForRecording = (...args) => recordingsUi.historyGroupForRecording(...args);
const recItemHtml = (...args) => recordingsUi.recItemHtml(...args);

function initDurTicks(root) {
  $$("[data-live-dur]", root).forEach(el => {
    if (!el._durAt) {
      el._durAt = Date.now();
      el._durBase = Number(el.dataset.durBase) || 0;
    }
  });
  tickLiveDurations();
}

function tickLiveDurations() {
  const now = Date.now();
  const viewId = state.view === "home" ? "#view-home"
    : state.view === "rooms" ? "#view-rooms"
    : state.view === "remote" ? "#view-remote" : "";
  const root = viewId ? $(viewId) : null;
  if (!root) return;
  $$("[data-live-dur]", root).forEach(el => {
    if (!el._durAt) { el._durAt = now; el._durBase = Number(el.dataset.durBase) || 0; }
    const elapsed = Math.max(0, (now - el._durAt) / 1000);
    el.textContent = fmtClock(el._durBase + elapsed);
  });
  $$("[data-host-elapsed]", root).forEach(el => {
    const started = Number(el.dataset.hostElapsed) || 0;
    const secs = started > 0 ? Math.max(0, Math.floor(now / 1000 - started)) : 0;
    el.textContent = fmtClock(secs);
  });
}

function renderHomeLists(h) {
  if (!h) return;
  const recs = Array.isArray(h.recording) ? h.recording : [];
  const hist = Array.isArray(h.history) ? h.history : [];

  const recBox = $("#recordingList");
  if (recBox) {
    const html = recs.length
      ? '<div class="hist-list">' + recs.map(r => recItemHtml(r, true)).join("") + "</div>"
      : '<div class="home-empty">暂无进行中的录制</div>';
    setHtml(recBox, html);
    initDurTicks(recBox);
  }
  const recHint = $("#recordingHint");
  if (recHint) recHint.textContent = recs.length ? "共 " + recs.length + " 个正在录制 · 实时更新" : "共 0 个正在录制";

  const hbox = $("#historyList");
  if (hbox) {
    const groups = groupHistory(hist);
    setHtml(hbox, groups.length
      ? '<div class="hist-list">' + groups.map(g => recItemHtml(g.latest, false, g)).join("") + "</div>"
      : '<div class="home-empty">暂无历史录制</div>');
  }
  const histHint = $("#historyHint");
  if (histHint) {
    const groups = groupHistory(hist);
    const rawTotal = Number(h.history_total);
    const total = (isFinite(rawTotal) && rawTotal >= 0) ? Math.max(rawTotal, hist.length) : hist.length;
    histHint.textContent = groups.length > 0
      ? "共 " + groups.length + " 条历史记录（按主播与日期合并）" + (hist.length < total ? " · 已合并显示最近 " + hist.length + " 次录制" : "")
      : "";
  }
}

function findHistoryRecording(id) {
  const hist = (state.health && Array.isArray(state.health.history)) ? state.health.history : [];
  return hist.find(r => String(r.id) === String(id)) || null;
}

async function playRecording(rec) {
  const id = String(rec.id);
  if (state.recBusy.has(id)) return;
  const rel = recordingRelFile(rec);
  if (!rel) { toast("没有找到可播放的 MP4 文件", true); return; }
  const root = recordingRoot(rec);
  state.recBusy.add(id);
  renderHomeLists(state.health);
  try {
    const slash = rel.lastIndexOf("/");
    const dir = slash >= 0 ? rel.slice(0, slash) : "";
    const base = rel.slice(slash + 1);
    /* 先通过录像库接口确认文件仍可访问，再用 entries[].path 播放 */
    const params = [];
    if (dir) params.push("path=" + encodeURIComponent(dir));
    if (root) params.push("root=" + encodeURIComponent(root));
    const data = await api("GET", "api/videos" + (params.length ? "?" + params.join("&") : ""));
    const entries = (data && Array.isArray(data.entries)) ? data.entries : [];
    const entry = entries.find(x => x && !x.is_dir && x.name === base);
    if (!entry) {
      toast("录像库中暂未找到该文件，可能仍在收尾或已被移动；请稍后到「视频」页查看", true);
      return;
    }
    openPlayer(entry, root);
  } catch (e) {
    toast("打开录像失败：" + (e && e.message ? e.message : "未知错误"), true);
  } finally {
    state.recBusy.delete(id);
    renderHomeLists(state.health);
  }
}

function openRecordingDir(rec) {
  const rel = recordingRelDir(rec);
  state.pendingFilesPath = rel === null ? "" : rel;
  state.pendingFilesRoot = rel === null ? null : recordingRoot(rec);
  if (rel === null) toast("未能定位录像所在目录，已打开录像库根目录");
  const ok = switchView("files");
  if (!ok) { state.pendingFilesPath = null; state.pendingFilesRoot = null; }
}

async function deleteRecording(rec) {
  const id = String(rec.id);
  if (state.recBusy.has(id)) return;
  const name = recordingName(rec, findRoom(rec.room_id));
  const lines = [
    "确定删除这条录像记录及其文件吗？",
    "",
    name,
    "开始时间：" + fmtTime(rec.started_at),
    "时长：" + fmtClock(rec.duration_sec) + " · 大小：" + fmtSize(rec.size_bytes),
    "",
    "将删除该录制由应用管理的各分段 MP4 / TS 文件，删除后不可恢复。",
  ];
  if (!confirm(lines.join("\n"))) return;
  state.recBusy.add(id);
  renderHomeLists(state.health);
  try {
    const r = await api("DELETE", "api/recordings/" + encodeURIComponent(rec.id));
    const parts = [];
    if (r && r.freed_bytes != null) parts.push("释放 " + fmtSize(r.freed_bytes));
    if (r && r.removed_files != null) parts.push("删除 " + r.removed_files + " 个文件");
    toast("录像「" + name + "」已删除" + (parts.length ? "（" + parts.join("，") + "）" : ""), false, { title: "录像已删除", source: "录像库", key: "recording-delete:" + id });
    try { await loadHealth(); } catch (e) { toast("录像已删除，但刷新列表失败：" + e.message, true); }
  } catch (e) {
    toast(e.message, true);
  } finally {
    state.recBusy.delete(id);
    renderHomeLists(state.health);
  }
}

/* 合并行删除：删除该主播当天合并的全部录制记录及其文件。 */
async function deleteHistoryGroup(group) {
  if (!group || !group.ids || !group.ids.length) return;
  const repId = String(group.latest.id);
  if (state.recBusy.has(repId)) return;
  const room = findRoom(group.latest.room_id);
  const name = recordingName(group.latest, room);
  const lines = [
    "确定删除这条历史记录及其全部文件吗？",
    "",
    name + (group.date ? " · " + group.date : ""),
    "合并录制：" + group.ids.length + " 次 · 文件：" + group.file_count + " 个",
    "开始时间：" + fmtTime(group.started_at),
    "总时长：" + fmtClock(group.duration_sec) + " · 总大小：" + fmtSize(group.size_bytes),
    "",
    "将删除该主播当天由应用管理的全部录制记录及 MP4 / TS 文件，删除后不可恢复。",
  ];
  if (!confirm(lines.join("\n"))) return;
  state.recBusy.add(repId);
  renderHomeLists(state.health);
  let removedFiles = 0, freed = 0, failed = 0, lastErr = "";
  try {
    for (let i = 0; i < group.ids.length; i++) {
      try {
        const r = await api("DELETE", "api/recordings/" + encodeURIComponent(group.ids[i]));
        if (r && r.removed_files != null) removedFiles += Number(r.removed_files) || 0;
        if (r && r.freed_bytes != null) freed += Number(r.freed_bytes) || 0;
      } catch (e) {
        failed += 1;
        lastErr = (e && e.message) ? e.message : "未知错误";
      }
    }
    const parts = [];
    if (freed > 0) parts.push("释放 " + fmtSize(freed));
    if (removedFiles > 0) parts.push("删除 " + removedFiles + " 个文件");
    if (failed > 0) toast("部分删除失败（" + failed + " 条）：" + lastErr, true);
    else toast("历史记录「" + name + "」已删除" + (parts.length ? "（" + parts.join("，") + "）" : ""), false, { title: "历史记录已删除", source: "录像库", key: "history-delete:" + repId });
    try { await loadHealth(); } catch (e) { toast("已删除，但刷新列表失败：" + e.message, true); }
  } finally {
    state.recBusy.delete(repId);
    renderHomeLists(state.health);
  }
}

function onHistoryClick(e) {
  const btn = e.target && e.target.closest ? e.target.closest("[data-rec-act]") : null;
  if (!btn || !$("#historyList").contains(btn) || btn.disabled) return;
  const id = btn.dataset.id;
  const rec = findHistoryRecording(id);
  if (!rec) {
    toast("该录制记录已不存在，正在刷新列表", true);
    loadHealth().catch(() => {});
    return;
  }
  const act = btn.dataset.recAct;
  if (act === "play") playRecording(rec);
  else if (act === "dir") openRecordingDir(rec);
  else if (act === "delete") {
    const group = historyGroupForRecording(id);
    if (group) deleteHistoryGroup(group);
    else deleteRecording(rec);
  }
}

/* ------------------------------ 直播间 ------------------------------ */

const roomsUi = createRoomsUi({
  state, $, esc, setHtml, platformLabel, roomName, safeImgUrl, qualityOptionsHtml,
  STATUS_TEXT, STATUS_CLASS, LIVE_STATUSES, ALERT_STATUSES, QUALITY_CODES, PLATFORMS,
});
const roomStatus = (...args) => roomsUi.roomStatus(...args);
const filteredRooms = (...args) => roomsUi.filteredRooms(...args);
const syncPlatformFilter = (...args) => roomsUi.syncPlatformFilter(...args);
const roomCardHtml = (...args) => roomsUi.roomCardHtml(...args);
const renderRooms = (...args) => roomsUi.renderRooms(...args);

function blurRoomGrid() {
  const grid = $("#roomGrid");
  const ae = document.activeElement;
  if (grid && ae && grid.contains(ae) && typeof ae.blur === "function") {
    try { ae.blur(); } catch (e) {}
  }
}

function mergeRoom(updated) {
  if (!updated || updated.id == null) return;
  const i = (state.rooms || []).findIndex(r => String(r.id) === String(updated.id));
  if (i >= 0) state.rooms[i] = updated;
}

async function loadRooms(force) {
  if (state.roomBusy.size > 0 && !force) return;
  if (state.loading.rooms && !force) return;
  state.loading.rooms = true;
  const seq = ++roomsSeq;
  try {
    const data = await api("GET", "api/rooms");
    if (seq !== roomsSeq) return;
    const rev = Number(data.state_revision || 0);
    if (rev && rev < state.stateRevision && !force) return;
    if (rev) state.stateRevision = Math.max(state.stateRevision, rev);
    state.rooms = Array.isArray(data.rooms) ? data.rooms : [];
    state.roomsLoaded = true;
    state.roomsError = "";
    if (Array.isArray(data.platforms) && data.platforms.length) {
      state.platforms = data.platforms
        .filter(p => p && p.id)
        .map(p => ({ id: String(p.id), label: String(p.label || PLATFORM_LABELS[p.id] || p.id) }));
    }
    syncPlatformFilter();
    renderRooms(false);
    if (state.health) renderHomeLists(state.health);
    renderAlerts();
    if (state.view === "logs") syncLogSelect();
  } catch (e) {
    if (seq !== roomsSeq) return;
    state.roomsError = (e && e.message) ? e.message : "请求失败";
    renderAlerts();
    throw e;
  } finally {
    state.loading.rooms = false;
  }
}

async function reloadRoomsAfterAction() {
  try { await loadRooms(true); } catch (e) { renderRooms(true); }
  loadHealth().catch(() => {});
}

async function roomAction(room, act) {
  if (act !== "check") return;
  const id = String(room.id);
  if (state.roomBusy.has(id)) return;
  const action = "check_now";
  state.roomBusy.add(id);
  if (room.enabled === false) {
    room.status = "resolving";
    room.disabled_badge_until = null;
  }
  blurRoomGrid();
  renderRooms(true);
  try {
    const r = await api("POST", "api/rooms/" + encodeURIComponent(id) + "/action", { action: action });
    toast((r && r.message) ? String(r.message) : "已请求立即检测直播间「" + roomName(room) + "」", false, { title: "已请求立即检测", source: "直播间", key: "room-check:" + id });
  } catch (e) {
    toast(e.message, true);
  } finally {
    state.roomBusy.delete(id);
    await reloadRoomsAfterAction();
  }
}

async function deleteRoom(room) {
  const id = String(room.id);
  if (state.roomBusy.has(id)) return;
  const name = roomName(room);
  const url = String(room.input_url || "");
  const msg = "确定删除直播间「" + name + "」吗？\n" + url + "\n\n删除后将停止该直播间的值守任务并移除配置；已录制的文件不会被删除。";
  if (!confirm(msg)) return;
  state.roomBusy.add(id);
  blurRoomGrid();
  renderRooms(true);
  try {
    await api("DELETE", "api/rooms/" + encodeURIComponent(id));
    toast("已删除直播间「" + name + "」", false, { title: "直播间已删除", source: "直播间", key: "room-delete:" + id });
  } catch (e) {
    toast(e.message, true);
  } finally {
    state.roomBusy.delete(id);
    await reloadRoomsAfterAction();
  }
}

async function changeRoomQuality(select, room) {
  const id = String(room.id);
  if (state.roomBusy.has(id)) return;
  const next = String(select.value || "");
  if (QUALITY_CODES.indexOf(next) < 0) return;
  const prev = room.quality;
  if (next === prev) return;
  state.roomBusy.add(id);
  blurRoomGrid();
  room.quality = next;
  renderRooms(true);
  try {
    const r = await api("PUT", "api/rooms/" + encodeURIComponent(id), { quality: next });
    if (r && r.room) mergeRoom(r.room);
    toast("直播间「" + roomName(room) + "」画质已更新为「" + qualityLabel(next) + "」", false, { title: "直播间画质已更新", source: "直播间", key: "room-quality:" + id, kind: "rooms.updated" });
  } catch (e) {
    room.quality = prev;
    toast(e.message, true);
  } finally {
    state.roomBusy.delete(id);
    await reloadRoomsAfterAction();
  }
}

async function changeRoomEnabled(input, room) {
  const id = String(room.id);
  if (state.roomBusy.has(id)) return;
  const desired = !!input.checked;
  const prev = room.enabled !== false;
  if (desired === prev) return;
  state.roomBusy.add(id);
  blurRoomGrid();
  room.enabled = desired;
  room.status = desired ? "pending" : "disabled";
  room.disabled_badge_until = null;
  room.last_checked_at = null;
  if (!desired) room.is_live = false;
  renderRooms(true);
  try {
    const r = await api("PUT", "api/rooms/" + encodeURIComponent(id), { enabled: desired });
    if (r && r.room) mergeRoom(r.room);
    toast(desired
      ? "直播间「" + roomName(room) + "」已启用自动检测与录制"
      : "直播间「" + roomName(room) + "」已暂停：正在停止当前录制，并停止后续检测与录制", false,
      { title: desired ? "直播间已启用" : "直播间已暂停", source: "直播间", key: "room-enabled:" + id, kind: "rooms.updated" });
  } catch (e) {
    room.enabled = prev;
    toast(e.message, true);
  } finally {
    state.roomBusy.delete(id);
    await reloadRoomsAfterAction();
  }
}

function parseRoomUrls(raw) {
  const text = String(raw == null ? "" : raw).trim();
  if (!text) return [];
  // 手机分享通常附带“7@9.com :0pm”等口令：只提取真正的 http(s) 链接，忽略其余文字。
  // 不联网访问短链；把提取出的链接原样交给后端做平台识别/规范化或给出明确提示。
  const matches = text.match(/https?:\/\/[^\s<>"'`\u0080-\uFFFF]+/g) || [];
  if (matches.length) {
    const urls = matches.map(s => s.replace(/[.,;:!?\]\)}]+$/g, "")).filter(Boolean);
    return Array.from(new Set(urls));
  }
  // 兼容原有不带 scheme 的地址与 B站纯数字房间号输入。
  return text.split(/[\s,，;；]+/).map(s => s.trim()).filter(Boolean);
}

function showAddResult(added, errors, summary) {
  const box = $("#addResult");
  if (!box) return;
  added = Array.isArray(added) ? added : [];
  errors = Array.isArray(errors) ? errors : [];
  let html = "";
  if (added.length || errors.length || summary) {
    const hasErr = errors.length > 0 || (!added.length && !!summary);
    const cls = hasErr ? (added.length ? "warn" : "bad") : "ok";
    let body = "";
    if (summary) {
      body += '<div class="add-summary"><b>' + esc(summary) + "</b></div>";
    }
    if (added.length) {
      body += '<div class="add-ok-line"><b>成功添加 ' + added.length + " 个直播间：</b>" +
        added.map(r => {
          const nm = roomName(r);
          const u = r && r.input_url ? String(r.input_url) : "";
          return "<div>· " + esc(nm) + (u ? "（" + esc(u) + "）" : "") + "</div>";
        }).join("") + "</div>";
    }
    if (errors.length) {
      body += "<div" + (added.length || summary ? ' class="mt8"' : "") + "><b>" + errors.length + " 个地址未能添加：</b><ul>" +
        errors.map(er => {
          const u = er && er.url ? String(er.url) : "";
          const m = er && er.error ? String(er.error) : "未知原因";
          return "<li>" + (u ? '<span class="mono">' + esc(u) + "</span>：" : "") + esc(m) + "</li>";
        }).join("") + "</ul></div>";
    }
    html = '<div class="alert ' + cls + ' dismissible" role="status">' + body +
      '<button class="alert-x" type="button" data-dismiss-add="1" title="关闭这条提示" aria-label="关闭添加结果">&times;</button></div>';
  }
  setHtml(box, html);
  box.hidden = !html;
}

async function addRooms() {
  if (state.adding) return;
  const ta = $("#newUrl"), aliasInput = $("#newAlias"), qSel = $("#newQuality"), modeSel = $("#newRecordMode");
  const urls = parseRoomUrls(ta ? ta.value : "");
  if (!urls.length) {
    // 添加直播间只使用弹窗内结果区，不再额外弹右上角全局通知，避免同一错误显示两遍。
    showAddResult([], [], "请先输入一条直播间地址");
    if (ta) { try { ta.focus(); } catch (e) {} }
    return;
  }
  if (urls.length > 1) {
    showAddResult([], [], "一次只能添加一个直播间链接，请只保留一条链接或分享文字");
    if (ta) { try { ta.focus(); } catch (e) {} }
    return;
  }
  const singleUrl = urls[0];
  const quality = (qSel && QUALITY_CODES.indexOf(qSel.value) >= 0) ? qSel.value : "origin";
  const recordMode = modeSel && modeSel.value === "remote" ? "remote" : "local";
  const alias = aliasInput ? aliasInput.value.trim() : "";
  const btn = $("#btnAddRoom");
  state.adding = true;
  if (btn) { btn.disabled = true; btn.textContent = "添加中…"; }
  const failUrls = errors => errors.map(er => er && er.url ? String(er.url) : "").filter(Boolean).join("\n");
  try {
    const r = await api("POST", "api/rooms", { urls: [singleUrl], quality: quality, alias: alias, record_mode: recordMode });
    const added = Array.isArray(r.added) ? r.added : [];
    const errors = Array.isArray(r.errors) ? r.errors : [];
    showAddResult(added, errors);
    if (Array.isArray(r.rooms)) {
      state.rooms = r.rooms;
      state.roomsLoaded = true;
      state.roomsError = "";
      syncPlatformFilter();
      renderRooms(true);
      renderAlerts();
    }
    if (ta) {
      if (errors.length) { const left = failUrls(errors); if (left) ta.value = left; }
      else ta.value = "";
    }
    if (aliasInput && added.length) aliasInput.value = "";
    loadRooms(true).catch(() => {});
    loadHealth().catch(() => {});
  } catch (e) {
    const errors = (e && e.data && Array.isArray(e.data.errors)) ? e.data.errors : [];
    const msg = (e && e.message) ? e.message : "添加失败";
    // 有逐地址错误时直接展示明细；摘要与明细相同时不再重复写一遍。
    if (errors.length) showAddResult([], errors);
    else showAddResult([], [], msg);
    if (ta && errors.length) { const left = failUrls(errors); if (left) ta.value = left; }
  } finally {
    state.adding = false;
    if (btn && btn.isConnected) { btn.disabled = false; btn.textContent = "添加"; }
  }
}

/* 添加直播间弹窗：与筛选、卡片同屏的右侧入口打开；不改变原有添加接口与表单字段。 */
function openAddRoomModal(opts) {
  const modal = $("#addRoomModal");
  if (!modal) return;
  state.addRoomLastFocus = document.activeElement;
  showAddResult([], []);
  modal.hidden = false;
  document.body.classList.add("modal-open");
  const ta = $("#newUrl");
  if (ta && !(opts && opts.fromTour)) setTimeout(() => { try { ta.focus(); } catch (e) {} }, 30);
}

function closeAddRoomModal() {
  const modal = $("#addRoomModal");
  if (!modal || modal.hidden) return;
  modal.hidden = true;
  const player = $("#playerModal");
  if (!player || player.hidden) document.body.classList.remove("modal-open");
  const last = state.addRoomLastFocus;
  state.addRoomLastFocus = null;
  if (last && typeof last.focus === "function" && document.contains(last)) {
    try { last.focus(); } catch (e) {}
  }
}

/* ------------------------------ 设置 ------------------------------ */

function normalizedValues(raw) {
  const out = {};
  VALUE_KEYS.forEach(k => {
    out[k] = (raw && raw[k] !== undefined && raw[k] !== null) ? raw[k] : DEFAULT_VALUES[k];
  });
  let pps = raw && Array.isArray(raw.platform_proxy_platforms) ? raw.platform_proxy_platforms.slice() : PLATFORM_PROXY_DEFAULT.slice();
  pps = pps.filter((id, i) => PLATFORMS.some(p => p.id === id) && pps.indexOf(id) === i);
  out.platform_proxy_platforms = pps;
  out.platform_proxy_streams = !!(raw && raw.platform_proxy_streams);
  let tps = raw && Array.isArray(raw.translate_platforms) ? raw.translate_platforms.slice() : PLATFORM_TRANSLATE_DEFAULT.slice();
  tps = tps.filter((id, i) => PLATFORMS.some(p => p.id === id) && tps.indexOf(id) === i);
  out.translate_platforms = tps;
  return out;
}

function findValueInput(key) {
  return $$("#settingsForm [data-value]").find(el => el.dataset.value === key) || null;
}

function findSecretInput(key) {
  return $$("#settingsForm [data-secret]").find(el => el.dataset.secret === key) || null;
}

function findSecretToggle(key) {
  return $$("#settingsForm [data-toggle-secret]").find(el => el.dataset.toggleSecret === key) || null;
}

function hideSettingsError() {
  const el = $("#settingsError");
  if (el) { el.hidden = true; el.textContent = ""; }
}

function showSettingsError(msg) {
  const el = $("#settingsError");
  if (el) { el.textContent = String(msg || ""); el.hidden = false; }
}

function renderValueRow(key, values) {
  const meta = VALUE_META[key];
  const val = values[key];
  let control = "";
  if (meta.type === "bool") {
    const on = !!val;
    control = '<label class="switch"><input type="checkbox" data-value="' + esc(key) + '"' + (on ? " checked" : "") +
      ' aria-label="' + esc(meta.label) + '"><span class="track"></span><span class="switch-label">' + (on ? "开启" : "关闭") + "</span></label>";
  } else if (meta.type === "text") {
    control = '<input type="text" data-value="' + esc(key) + '" value="' + esc(val == null ? "" : String(val)) +
      '" maxlength="' + esc(String(meta.maxlength || 512)) + '" autocomplete="off" spellcheck="false" aria-label="' + esc(meta.label) + '">';
  } else if (meta.type === "textarea") {
    control = '<textarea data-value="' + esc(key) + '" rows="3" maxlength="32768" autocomplete="off" spellcheck="false" placeholder="' +
      esc(meta.placeholder || "") + '" aria-label="' + esc(meta.label) + '">' + esc(val == null ? "" : String(val)) + "</textarea>";
  } else if (meta.type === "select") {
    const shown = String(val == null ? "" : val);
    const options = Array.isArray(meta.options) ? meta.options : QUALITIES;
    control = '<select data-value="' + esc(key) + '" aria-label="' + esc(meta.label) + '">' +
      options.map(q => '<option value="' + esc(q.value) + '"' + (q.value === shown ? " selected" : "") + ">" + esc(q.label) + "</option>").join("") +
      "</select>";
  } else if (meta.type === "optional_number") {
    let num = "";
    if (val !== null && val !== undefined && val !== "" && isFinite(Number(val))) num = String(val);
    control = '<input type="number" inputmode="decimal" data-value="' + esc(key) + '" value="' + esc(num) + '" min="' + esc(String(meta.min)) +
      '" max="' + esc(String(meta.max)) + '" step="' + esc(meta.step || "0.1") + '" placeholder="留空（不发送）" aria-label="' + esc(meta.label) + '">';
  } else {
    let num = "";
    if (val !== null && val !== undefined && val !== "" && isFinite(Number(val))) num = String(val);
    control = '<input type="number" inputmode="decimal" data-value="' + esc(key) + '" value="' + esc(num) + '" min="' + esc(String(meta.min)) +
      '" max="' + esc(String(meta.max)) + '" step="' + esc(meta.step || "1") + '" aria-label="' + esc(meta.label) + '">';
  }
  return '<div class="form-row">' +
    '<div class="label"><div class="name">' + esc(meta.label) + '</div><div class="code">' + esc(meta.code) + "</div></div>" +
    '<div class="control">' + control + '<div class="help">' + esc(meta.help) + "</div></div>" +
  "</div>";
}

/* App 本机日志设置：全宽总览 + 全局轮转策略卡 + 各日志类型占用/清理/保存卡。
 * 只改变渲染外壳；字段仍通过 data-value 写入原 log_* 设置项，由右上角「保存修改」统一提交。 */
const APP_LOG_GROUP_META = {
  app: { glyph: "应", tone: "info", label: "应用运行日志", desc: "App 主进程、录制引擎与调度运行日志" },
  rooms: { glyph: "播", tone: "info", label: "直播间业务日志", desc: "直播间业务操作、状态变化与录制关联日志" },
  translation: { glyph: "译", tone: "info", label: "标题翻译日志", desc: "直播间标题翻译请求、兼容性与重试日志" },
  remote: { glyph: "远", tone: "diag", label: "远程调度与组件更新日志", desc: "远程主机调度、组件更新与拉回处理日志" },
  tunnel: { glyph: "隧", tone: "diag", label: "本机远程隧道日志", desc: "本机 Hysteria 远程隧道运行日志" },
  audit: { glyph: "审", tone: "audit", label: "远程操作审计", desc: "远程操作审计记录；清理不可恢复，并会追加一条手动清理审计记录" },
  launcher: { glyph: "启", tone: "info", label: "启动器日志", desc: "App 启动器与守护进程日志" },
  other: { glyph: "他", tone: "info", label: "其他日志", desc: "其他本机 .log / .jsonl 日志文件" },
};

let appLogStatsCache = null;
let appLogStatsError = "";
let appLogStatsSeq = 0;

function appLogGroupLabel(group) {
  if (group === "all") return "全部本机日志";
  const meta = APP_LOG_GROUP_META[group];
  if (meta && meta.label) return meta.label;
  const groups = (appLogStatsCache && Array.isArray(appLogStatsCache.groups)) ? appLogStatsCache.groups : [];
  const g = groups.find(x => x && x.id === group);
  return (g && g.label) ? String(g.label) : "该类型本机日志";
}

/* 单字段：保留 VALUE_META 的范围/步进/选项；数字输入框的值仍是原始数值，单位后缀只做展示。 */
function appLogFieldHtml(key, values) {
  const meta = VALUE_META[key] || {};
  const val = values[key];
  if (key === "log_rotation") {
    const shown = String(val == null ? "size" : val);
    const options = Array.isArray(meta.options) ? meta.options : [];
    return '<div class="app-log-field app-log-field-select" data-log-field="log_rotation">' +
      '<div class="app-log-field-label"><label for="appLogRotation">' + esc(meta.label || "日志轮转方式") + '</label>' +
      '<small>决定何时切出新文件以及哪些约束生效；切换后下方只显示当前模式实际使用的字段，规则预览实时更新。</small></div>' +
      '<div class="app-log-field-control"><select id="appLogRotation" data-value="log_rotation" aria-label="' + esc(meta.label || "日志轮转方式") + '">' +
        options.map(o => '<option value="' + esc(o.value) + '"' + (o.value === shown ? " selected" : "") + ">" + esc(o.label) + "</option>").join("") +
      "</select></div></div>";
  }
  let num = "";
  if (val !== null && val !== undefined && val !== "" && isFinite(Number(val))) num = String(val);
  const unit = key === "log_max_bytes_mb" ? "MiB" : key === "log_max_days" ? "天" : "个";
  const modeAttr = key === "log_max_days" ? "daily both" : "size both";
  let label = meta.label || key;
  let hint = meta.help || "";
  if (key === "log_max_bytes_mb") {
    label = "单个日志大小上限";
    hint = "单个文件写满后切出新文件；仅在按文件大小或按大小和日期模式下生效，按日期模式不使用大小上限。";
  } else if (key === "log_max_days") {
    label = "日志保留天数";
    hint = "本地自然日变化后切新文件，并删除超过该天数的旧归档；按文件大小模式不使用保留天数。";
  } else if (key === "log_keep_files") {
    label = "保留历史文件数";
    hint = "含正在写入的文件：例如填 3 表示当前正在写 1 份 + 历史归档 2 份；达到槽位上限后最旧的归档会被覆盖删除。";
  }
  const inputId = "appLogInput_" + key;
  return '<div class="app-log-field" data-log-field="' + esc(key) + '" data-log-mode="' + modeAttr + '">' +
    '<div class="app-log-field-label"><label for="' + esc(inputId) + '">' + esc(label) + "</label>" +
    '<small>' + esc(hint) + "</small></div>" +
    '<div class="app-log-field-control"><div class="app-log-input-unit">' +
      '<input id="' + esc(inputId) + '" type="number" inputmode="decimal" data-value="' + esc(key) + '" value="' + esc(num) + '" min="' + esc(String(meta.min)) +
      '" max="' + esc(String(meta.max)) + '" step="' + esc(String(meta.step || "1")) + '" aria-label="' + esc(label + "（" + unit + "）") + '">' +
      '<span class="app-log-unit" aria-hidden="true">' + esc(unit) + "</span>" +
    "</div></div></div>";
}

function renderAppLogOverviewHtml() {
  return '<section class="app-log-overview" id="appLogOverview" aria-label="App 本机日志总览">' +
    '<div class="app-log-overview-top">' +
      '<span class="app-log-glyph pref">总</span>' +
      '<div class="app-log-overview-title"><h3>App 本机日志总览</h3><div class="desc">应用、直播间、翻译、远程调度、隧道、审计等本机日志共用一套全局轮转策略；远程 Agent 的日志策略、占用统计与手动清理请在 Agent 面板单独管理。</div></div>' +
      '<span class="fill"></span>' +
      '<span class="pill" id="appLogOverviewPill">读取统计中…</span>' +
    "</div>" +
    '<div class="app-log-ov-main">' +
      '<span class="app-log-ov-used" id="appLogTotalUsed">—</span>' +
      '<span class="app-log-ov-total" id="appLogTotalBudget">正在读取本机日志占用…</span>' +
      '<span class="fill"></span>' +
      '<button class="btn sm ghost" type="button" data-refresh-app-log title="重新读取本机日志占用统计（不保存设置）">刷新统计</button>' +
    "</div>" +
    '<div class="app-log-usage-bar" id="appLogUsageBar" hidden><i id="appLogUsageBarFill" style="width:0%"></i></div>' +
    '<div class="app-log-ov-facts" id="appLogOverviewFacts"></div>' +
    '<div class="app-log-policy-summary" id="appLogPolicySummary"></div>' +
    "</section>";
}

function renderAppLogPolicyCardHtml(values) {
  return '<section class="app-log-policy-card" id="logPolicyBox">' +
    '<div class="app-log-card-head"><span class="app-log-glyph pref">轮</span><div><h3>本机日志轮转策略</h3>' +
      '<div class="desc">全局策略：决定本机各类日志何时切出新文件、保留多少份与多少天。只显示当前模式实际使用的字段；保存后对之后写入的本机日志立即生效。</div></div></div>' +
    '<div class="app-log-fields">' +
      appLogFieldHtml("log_rotation", values) +
      appLogFieldHtml("log_max_bytes_mb", values) +
      appLogFieldHtml("log_max_days", values) +
      appLogFieldHtml("log_keep_files", values) +
    "</div>" +
    '<div id="logRulePreview" class="app-log-rule-preview" role="status" aria-live="polite"></div>' +
    "</section>";
}

function appLogPolicyValues() {
  const box = $("#logPolicyBox");
  const saved = normalizedValues((settingsState.data && settingsState.data.values) || {});
  const savedMode = saved.log_rotation === "daily" || saved.log_rotation === "both" ? saved.log_rotation : "size";
  const fallback = { mode: savedMode, mb: Number(saved.log_max_bytes_mb), days: Number(saved.log_max_days), keep: Number(saved.log_keep_files) };
  if (!box) return { mode: fallback.mode, mb: fallback.mb, days: fallback.days, keep: fallback.keep, saved: fallback };
  const sel = box.querySelector('[data-value="log_rotation"]');
  const mode = sel ? (sel.value === "daily" || sel.value === "both" ? sel.value : "size") : fallback.mode;
  const numVal = (key, fb) => {
    const el = box.querySelector('[data-value="' + key + '"]');
    if (!el) return fb;
    const raw = String(el.value == null ? "" : el.value).trim();
    if (raw === "") return NaN;
    const n = Number(raw);
    return isFinite(n) ? n : NaN;
  };
  return {
    mode: mode,
    mb: numVal("log_max_bytes_mb", fallback.mb),
    days: numVal("log_max_days", fallback.days),
    keep: numVal("log_keep_files", fallback.keep),
    saved: fallback,
  };
}

function appLogPolicyDirty(pv) {
  const s = pv.saved;
  if (!s) return false;
  if (pv.mode !== s.mode) return true;
  const diff = (a, b) => !Number.isFinite(a) || !Number.isFinite(Number(b)) || a !== Number(b);
  return diff(pv.mb, s.mb) || diff(pv.days, s.days) || diff(pv.keep, s.keep);
}

/* 规则预览/总览共用同一份策略推导，确保文字与单位真实反映后端语义（MiB=1024×1024 字节）。 */
function appLogPolicyInfo(pv) {
  const mode = pv.mode === "daily" || pv.mode === "both" ? pv.mode : "size";
  const mbOk = Number.isFinite(pv.mb) && pv.mb >= 1 && pv.mb <= 1024 && Math.floor(pv.mb) === pv.mb;
  const daysOk = Number.isFinite(pv.days) && pv.days >= 1 && pv.days <= 365 && Math.floor(pv.days) === pv.days;
  const keepOk = Number.isFinite(pv.keep) && pv.keep >= 1 && pv.keep <= 20 && Math.floor(pv.keep) === pv.keep;
  const modeLabel = mode === "daily" ? "按日期" : mode === "both" ? "按大小和日期" : "按文件大小";
  let summaryParts = [];
  let previewHtml = "";
  let invalid = false;
  if (mode === "size") {
    if (mbOk && keepOk) {
      const archives = Math.max(0, pv.keep - 1);
      const maxPer = Number((pv.mb * pv.keep).toFixed(2));
      previewHtml = "当前规则：单个日志文件达到 <b>" + esc(String(pv.mb)) + " MiB</b> 时切出新文件；每个日志最多保留 <b>" + esc(String(pv.keep)) +
        " 个文件（含正在写入）</b>，即当前正在写入 1 份 + 历史归档 <b>" + esc(String(archives)) + "</b> 份；理论最大约 <b>" + esc(String(maxPer)) +
        " MiB/类</b>。按文件大小模式不按天数删除归档，保留天数不参与本模式。";
    } else {
      invalid = true;
      previewHtml = "按文件大小：请填写有效的<b>单个日志大小上限</b>（1–1024 的整数，MiB）和<b>保留历史文件数</b>（1–20 的整数，含正在写入）。";
    }
    summaryParts = [
      mbOk ? pv.mb + " MiB/文件" : "大小上限待填写",
      keepOk ? "每类最多 " + pv.keep + " 个文件（含正在写入）" : "保留文件数待填写",
    ];
  } else if (mode === "daily") {
    if (daysOk) {
      previewHtml = "当前规则：本地自然日变化后切出新文件，每天最多一个当前文件；只保留最近 <b>" + esc(String(pv.days)) +
        " 天</b>内修改过的日志文件，更早的日期归档会被删除。此模式不使用大小上限；为防磁盘占满，归档槽位仍沿用内部保留值（含正在写入）。";
    } else {
      invalid = true;
      previewHtml = "按日期：请填写有效的<b>日志保留天数</b>（1–365 的整数，天）。";
    }
    summaryParts = [daysOk ? "保留最近 " + pv.days + " 天" : "保留天数待填写", "归档槽位沿用内部保留值"];
  } else {
    if (mbOk && daysOk && keepOk) {
      const archives = Math.max(0, pv.keep - 1);
      const maxPer = Number((pv.mb * pv.keep).toFixed(2));
      previewHtml = "当前规则：单个日志文件达到 <b>" + esc(String(pv.mb)) + " MiB</b> 或本地自然日变化，任一满足即切出新文件；每个日志最多保留 <b>" + esc(String(pv.keep)) +
        " 个文件（含正在写入）</b>，即当前正在写入 1 份 + 历史归档 <b>" + esc(String(archives)) + "</b> 份；历史归档超过 <b>" + esc(String(pv.days)) +
        " 天</b>也会被删除；理论最大约 <b>" + esc(String(maxPer)) + " MiB/类</b>（实际受天数清理影响可能更小）。";
    } else {
      invalid = true;
      previewHtml = "按大小和日期：请填写有效的<b>单个日志大小上限</b>（1–1024 的整数，MiB）、<b>日志保留天数</b>（1–365 的整数，天）和<b>保留历史文件数</b>（1–20 的整数，含正在写入）。";
    }
    summaryParts = [
      mbOk ? pv.mb + " MiB/文件" : "大小上限待填写",
      keepOk ? "每类最多 " + pv.keep + " 个文件（含正在写入）" : "保留文件数待填写",
      daysOk ? "保留最近 " + pv.days + " 天" : "保留天数待填写",
    ];
  }
  const perLogBytes = mode !== "daily" && mbOk && keepOk ? pv.mb * 1024 * 1024 * pv.keep : null;
  return { mode: mode, modeLabel: modeLabel, summary: modeLabel + " · " + summaryParts.join(" · "), previewHtml: previewHtml, invalid: invalid, perLogBytes: perLogBytes };
}

function appLogPolicySummaryHtml(info, dirty) {
  let note = "";
  if (info.invalid) note = "当前输入不完整，请先补全有效的策略参数";
  else if (dirty) note = "表单有未保存的日志策略修改，保存后才会实际生效";
  return '<span class="app-log-policy-label">策略摘要</span><span>' + esc(info.summary) + "</span>" +
    (note ? '<span class="app-log-policy-dirty">' + esc(note) + "</span>" : "");
}

/* 策略预算用显式 MiB 展示，与输入后缀/规则预览一致（后端按 1024×1024 字节计）。 */
function appLogMiB(mib) {
  const n = Number(mib);
  if (!isFinite(n)) return "—";
  return (Math.abs(n - Math.round(n)) < 1e-9 ? String(Math.round(n)) : n.toFixed(2).replace(/\.?0+$/, "")) + " MiB";
}

function updateAppLogOverviewPolicy(pv) {
  pv = pv || appLogPolicyValues();
  const info = appLogPolicyInfo(pv);
  const dirty = appLogPolicyDirty(pv);
  const cache = appLogStatsCache;
  const summary = $("#appLogPolicySummary");
  if (!cache) {
    if (summary) summary.innerHTML = appLogPolicySummaryHtml(info, dirty);
    return;
  }
  const groups = Array.isArray(cache.groups) ? cache.groups : [];
  const logicalTotal = groups.reduce((n, g) => n + (Number(g.logical_files) || 0), 0);
  const used = Number(cache.total_bytes) || 0;
  const fileCount = Number(cache.file_count) || 0;
  const activeCount = groups.reduce((n, g) => n + ((Array.isArray(g.files) ? g.files : []).filter(f => f && f.current).length), 0);
  const perLog = info.perLogBytes;
  const budget = perLog != null ? perLog * logicalTotal : null;

  const usedEl = $("#appLogTotalUsed");
  if (usedEl) usedEl.textContent = fmtSize(used);
  const budgetEl = $("#appLogTotalBudget");
  if (budgetEl) {
    if (budget != null && perLog != null) {
      budgetEl.textContent = "/ 策略预算约 " + appLogMiB(pv.mb * pv.keep * logicalTotal) + "（" + logicalTotal + " 个逻辑日志 × " + appLogMiB(pv.mb * pv.keep) + "/类）";
      budgetEl.title = "按当前策略与现有逻辑日志数估算：单个日志最多保留 " + pv.mb + " MiB × " + pv.keep + " 个文件槽位；实际占用可能因按天清理或尚未写满而更小。";
    } else if (pv.mode === "daily") {
      budgetEl.textContent = "/ 按日期保留 " + (Number.isFinite(pv.days) ? pv.days + " 天" : "天数待填写") + "（无大小预算）";
      budgetEl.title = "按日期模式不使用大小上限；只保留最近设置天数内修改过的归档，归档槽位仍沿用内部保留值。";
    } else {
      budgetEl.textContent = "/ 策略预算待补全参数";
      budgetEl.title = "";
    }
  }
  const bar = $("#appLogUsageBar");
  const fill = $("#appLogUsageBarFill");
  if (bar && fill) {
    if (budget != null && budget > 0) {
      const pct = Math.min(100, used / budget * 100);
      bar.hidden = false;
      fill.style.width = pct.toFixed(2) + "%";
      bar.className = "app-log-usage-bar" + (used > budget ? " bad" : pct >= 85 ? " warn" : "");
    } else {
      bar.hidden = true;
      fill.style.width = "0%";
      bar.className = "app-log-usage-bar";
    }
  }
  const facts = $("#appLogOverviewFacts");
  if (facts) {
    const parts = [fileCount + " 个日志文件", logicalTotal + " 个逻辑日志", activeCount + " 个正在写入"];
    if (budget != null && budget > 0) parts.push("预算使用率 " + (used / budget * 100).toFixed(1) + "%");
    facts.innerHTML = parts.map(p => "<span>" + esc(p) + "</span>").join("");
  }
  if (summary) summary.innerHTML = appLogPolicySummaryHtml(info, dirty);

  const pill = $("#appLogOverviewPill");
  if (pill) {
    let cls = "pill ok";
    let text = "轮转策略生效中";
    if (info.invalid || dirty) { cls = "pill warn"; text = "策略预览（未保存）"; }
    else if (budget != null && budget > 0 && used > budget) { cls = "pill bad"; text = "超出策略预算估算"; }
    else if (budget != null && budget > 0 && used / budget >= 0.85) { cls = "pill warn"; text = "接近策略预算"; }
    else if (!fileCount) { cls = "pill"; text = "暂无本机日志"; }
    pill.className = cls;
    pill.textContent = text;
  }
}

function renderAppLogOverviewLoading() {
  const pill = $("#appLogOverviewPill");
  if (pill) { pill.className = "pill"; pill.textContent = "读取统计中…"; }
  const usedEl = $("#appLogTotalUsed");
  if (usedEl) usedEl.textContent = "—";
  const budgetEl = $("#appLogTotalBudget");
  if (budgetEl) budgetEl.textContent = "正在读取本机日志占用…";
  const bar = $("#appLogUsageBar");
  if (bar) bar.hidden = true;
  const facts = $("#appLogOverviewFacts");
  if (facts) facts.innerHTML = "";
  updateAppLogOverviewPolicy();
}

function renderAppLogOverviewError(msg) {
  const pill = $("#appLogOverviewPill");
  if (pill) { pill.className = "pill bad"; pill.textContent = "统计读取失败"; }
  const usedEl = $("#appLogTotalUsed");
  if (usedEl) usedEl.textContent = "—";
  const budgetEl = $("#appLogTotalBudget");
  if (budgetEl) budgetEl.textContent = "无法读取本机日志占用";
  const bar = $("#appLogUsageBar");
  if (bar) bar.hidden = true;
  const facts = $("#appLogOverviewFacts");
  if (facts) facts.innerHTML = '<span class="app-log-overview-error">读取失败：' + esc(msg || "请求失败") + "</span>";
  updateAppLogOverviewPolicy();
}

function updateLogPolicyUI() {
  const box = $("#logPolicyBox");
  if (!box) return;
  const sel = box.querySelector('[data-value="log_rotation"]');
  if (!sel) return;
  const mode = sel.value === "daily" || sel.value === "both" ? sel.value : "size";
  box.querySelectorAll("[data-log-mode]").forEach(row => {
    row.hidden = !String(row.dataset.logMode || "").split(/\s+/).includes(mode);
  });
  const pv = appLogPolicyValues();
  const info = appLogPolicyInfo(pv);
  const prev = $("#logRulePreview");
  if (prev) {
    prev.innerHTML = info.previewHtml;
    prev.className = "app-log-rule-preview" + (info.invalid ? " invalid" : "");
  }
  updateAppLogOverviewPolicy(pv);
}

function appLogTypeCardHtml(g) {
  const id = String(g.id || "");
  const meta = APP_LOG_GROUP_META[id] || { glyph: "志", tone: "info", label: "本机日志", desc: "本机日志文件" };
  const label = String(g.label || meta.label || id || "日志");
  const files = (Array.isArray(g.files) ? g.files.slice() : []).sort((a, b) =>
    (Number(b.current) || 0) - (Number(a.current) || 0) ||
    (Number(b.modified_at) || 0) - (Number(a.modified_at) || 0) ||
    String(a.name || "").localeCompare(String(b.name || ""))
  );
  const fileCount = Number(g.file_count) || files.length;
  const totalBytes = Number(g.total_bytes) || 0;
  const activeBytes = Number(g.active_bytes) || 0;
  const logicalNum = Number(g.logical_files);
  const logicalText = Number.isFinite(logicalNum) ? String(logicalNum) : "—";
  const currentFiles = files.filter(f => f && f.current);
  const archiveCount = files.filter(f => f && !f.current).length;
  const currentCount = currentFiles.length;
  const lastMod = Number(g.last_modified) || 0;
  const updated = lastMod ? new Date(lastMod * 1000).toLocaleString("zh-CN", { hour12: false }) : "—";
  const currentNames = currentFiles.map(f => String(f.name || "")).filter(Boolean);
  const currentSub = currentCount ? currentNames.join("、") : "无正在写入文件";
  const rows = files.length ? files.map(f => {
    const isCur = !!f.current;
    const badge = isCur ? '<span class="app-log-badge current">正在写入</span>' : '<span class="app-log-badge archive">历史归档</span>';
    const when = Number(f.modified_at) ? new Date(Number(f.modified_at) * 1000).toLocaleString("zh-CN", { hour12: false }) : "—";
    const name = String(f.name || "");
    return '<div class="app-log-file-row" role="listitem">' +
      '<span class="app-log-file-name" title="' + esc(name) + '">' + esc(name) + "</span>" + badge +
      '<span class="app-log-file-time" title="修改时间 ' + esc(when) + '">' + esc(when) + "</span>" +
      '<span class="app-log-file-size">' + esc(fmtSize(f.size)) + "</span></div>";
  }).join("") : '<div class="app-log-file-empty">该类型暂无日志文件</div>';
  const disabled = fileCount <= 0 ? " disabled" : "";
  return '<section class="app-log-type-card" data-log-group="' + esc(id) + '">' +
    '<div class="app-log-card-head"><span class="app-log-glyph ' + esc(meta.tone) + '">' + esc(meta.glyph) + "</span>" +
      '<div><h4>' + esc(label) + '</h4><div class="desc">' + esc(meta.desc) + "</div></div>" +
      (currentCount ? '<span class="pill ok app-log-type-pill">正在写入 ' + esc(String(currentCount)) + "</span>" : '<span class="pill app-log-type-pill">无文件</span>') +
    "</div>" +
    '<div class="app-log-type-stats">' +
      '<div class="app-log-stat"><span>占用合计</span><b>' + esc(fmtSize(totalBytes)) + "</b><small>当前写入 " + esc(fmtSize(activeBytes)) + "</small></div>" +
      '<div class="app-log-stat"><span>逻辑文件数</span><b>' + esc(logicalText) + " 个</b><small>当前与归档按日志名合并计数</small></div>" +
      '<div class="app-log-stat"><span>当前文件</span><b>' + esc(String(currentCount)) + ' 个</b><small title="' + esc(currentSub) + '">' + esc(currentSub) + "</small></div>" +
      '<div class="app-log-stat"><span>全部文件</span><b>' + esc(String(fileCount)) + " 个</b><small>历史归档 " + esc(String(archiveCount)) + " 个</small></div>" +
    "</div>" +
    '<div class="app-log-files-scroll" role="list" aria-label="' + esc(label) + '文件明细">' + rows + "</div>" +
    '<div class="app-log-type-foot"><span class="app-log-updated">最后更新 ' + esc(updated) + " · 共 " + esc(String(fileCount)) + ' 个文件</span><span class="fill"></span>' +
      '<button class="btn sm" type="button" data-save-app-log="' + esc(id) + '"' + disabled + ' title="打包保存该类型本机日志到录像目录的 Logs 文件夹（不保存策略设置）">保存日志</button>' +
      '<button class="btn sm ghost danger" type="button" data-clear-app-log="' + esc(id) + '"' + disabled + ' title="清理该类型历史归档并原地清空当前文件">清理日志</button>' +
    "</div></section>";
}

function bindAppLogUsageEvents(box) {
  $$("[data-clear-app-log]", box).forEach(btn => btn.addEventListener("click", () => clearAppLogs(btn.dataset.clearAppLog, btn)));
  $$("[data-save-app-log]", box).forEach(btn => btn.addEventListener("click", () => saveAppLogs(btn.dataset.saveAppLog, btn)));
  const allBtn = box.querySelector("[data-clear-all-app-logs]");
  if (allBtn) allBtn.addEventListener("click", () => clearAppLogs("all", allBtn));
  const saveAll = box.querySelector("[data-save-all-app-logs]");
  if (saveAll) saveAll.addEventListener("click", () => saveAppLogs("all", saveAll));
}

function renderAppLogUsage() {
  const box = $("#logUsageContent");
  if (!box) return;
  if (appLogStatsError && !appLogStatsCache) {
    const errHtml = '<div class="app-log-error-box"><div><b>读取本机日志占用失败</b><span class="muted">' + esc(appLogStatsError) + '</span></div>' +
      '<button class="btn sm" type="button" data-refresh-app-log>重试</button></div>';
    setHtml(box, errHtml);
    return;
  }
  const d = appLogStatsCache;
  if (!d) return;
  const groups = Array.isArray(d.groups) ? d.groups : [];
  const cards = groups.map(appLogTypeCardHtml).join("");
  const totalFiles = Number(d.file_count) || 0;
  const errBanner = appLogStatsError
    ? '<div class="app-log-error-box compact"><div><b>刷新统计失败</b><span class="muted">' + esc(appLogStatsError) + "，当前显示上次统计结果</span></div>" +
      '<button class="btn sm" type="button" data-refresh-app-log>重试</button></div>'
    : "";
  const html = errBanner +
    '<div class="app-log-type-grid">' + (cards || '<div class="app-log-empty-box muted">暂无本机日志类型信息</div>') + "</div>" +
    '<div class="app-log-actions-bar">' +
      '<span class="app-log-actions-note">保存日志：再次脱敏并打包 ZIP 到录像目录的 Logs 文件夹；清理日志：删除历史归档并原地清空当前文件，不停止录制。策略修改请使用右上角保存按钮统一提交。</span>' +
      '<span class="fill"></span>' +
      '<button class="btn sm" type="button" data-save-all-app-logs' + (totalFiles ? "" : " disabled") + ' title="打包保存全部本机日志到 Logs 文件夹（不保存策略设置）">保存全部日志</button>' +
      '<button class="btn sm ghost danger" type="button" data-clear-all-app-logs' + (totalFiles ? "" : " disabled") + ' title="清理全部本机日志历史归档并清空当前文件">清理全部本机日志</button>' +
    "</div>";
  if (!setHtml(box, html)) return;
  bindAppLogUsageEvents(box);
}

async function loadAppLogStats() {
  const box = $("#logUsageContent");
  if (!box) return;
  const seq = ++appLogStatsSeq;
  appLogStatsError = "";
  if (appLogStatsCache) {
    renderAppLogUsage();
    updateAppLogOverviewPolicy();
  } else {
    renderAppLogOverviewLoading();
    setHtml(box, '<div class="muted app-log-loading">正在读取本机日志占用…</div>');
  }
  try {
    const d = await api("GET", "api/logs/stats");
    if (seq !== appLogStatsSeq) return;
    appLogStatsCache = (d && typeof d === "object") ? d : { groups: [], total_bytes: 0, file_count: 0 };
    appLogStatsError = "";
    renderAppLogUsage();
    updateAppLogOverviewPolicy();
  } catch (e) {
    if (seq !== appLogStatsSeq) return;
    appLogStatsError = (e && e.message) ? e.message : "请求失败";
    renderAppLogUsage();
    if (appLogStatsCache) {
      updateAppLogOverviewPolicy();
      const pill = $("#appLogOverviewPill");
      if (pill) { pill.className = "pill warn"; pill.textContent = "统计刷新失败（显示上次结果）"; }
    } else {
      renderAppLogOverviewError(appLogStatsError);
    }
  }
}

async function saveAppLogs(group, btn) {
  const label = appLogGroupLabel(group);
  if (!confirm("确认把「" + label + "」保存到飞牛录像目录的 Logs 文件夹？\n将再次脱敏并生成 ZIP；保存包由您在飞牛文件管理中自行取用，App 与 Agent 不会自动删除。")) return;
  if (btn) { btn.disabled = true; btn.dataset.old = btn.textContent; btn.textContent = "正在保存…"; }
  try {
    const d = await api("POST", "api/logs/save", { group }, { timeoutMs: 60000 });
    const savedText = (d && d.message) ? String(d.message) : "日志「" + label + "」已保存到录像目录的 Logs 文件夹";
    toast(savedText, false, { title: "日志已保存", source: "日志与诊断", key: "logs-save:" + group, timeout: 4500, kind: "logs.saved" });
  } catch (e) { toast("保存失败：" + (e && e.message ? e.message : String(e)), true); }
  finally { if (btn && btn.isConnected) { btn.disabled = false; btn.textContent = btn.dataset.old || btn.textContent; } }
}

async function clearAppLogs(group, btn) {
  const label = appLogGroupLabel(group);
  const extra = group === "audit" || group === "all" ? "\n审计日志清空后不可恢复，将写入一条新的手动清理审计记录。" : "";
  const scope = group === "all" ? "全部本机日志的历史归档" : "该类型全部历史归档";
  if (!confirm("确认清理「" + label + "」？\n将删除" + scope + "，并把正在写入的当前文件原地清空为 0 字节；不会删除配置文件或停止录制。" + extra)) return;
  if (btn) btn.disabled = true;
  try {
    const d = await api("POST", "api/logs/clear", { group: group }, { timeoutMs: 20000 });
    const clearedText = (d && d.message) ? String(d.message) : "日志「" + label + "」的历史归档已清理";
    toast(clearedText, false, { title: "日志已清理", source: "日志与诊断", key: "logs-clear:" + group, timeout: 4500, kind: "logs.saved" });
    await loadAppLogStats();
  } catch (e) {
    toast("清理失败：" + (e && e.message ? e.message : String(e)), true);
  } finally {
    if (btn && btn.isConnected) btn.disabled = false;
  }
}

function renderProxyPlatforms(values) {
  const selected = new Set(Array.isArray(values.platform_proxy_platforms) ? values.platform_proxy_platforms : PLATFORM_PROXY_DEFAULT);
  const streams = !!values.platform_proxy_streams;
  return '<div class="form-row">' +
    '<div class="label"><div class="name">通过代理的平台</div><div class="code">网络代理 / platform_proxy_platforms</div></div>' +
    '<div class="control"><div class="proxy-platforms">' +
      PLATFORMS.map(p => '<label class="check-inline proxy-platform-option"><input type="checkbox" data-proxy-platform="' + esc(p.id) + '"' +
        (selected.has(p.id) ? " checked" : "") + '><span>' + esc(p.label) + "</span></label>").join("") +
    '</div><div class="help">只勾选需要代理才能访问平台 API 的平台（例如 SOOP、PandaTV 的区域限制）；未勾选的平台始终直连。</div>' +
    '<label class="check-inline proxy-stream-option"><input type="checkbox" id="chkProxyStreams" data-proxy-streams' + (streams ? " checked" : "") + '><span>同时代理所选平台的 FFmpeg 拉流（仅支持 SOCKS5 上游）</span></label>' +
    '<div class="help">默认关闭：直播流由 FFmpeg 直连 CDN。开启后，只对上面勾选的平台，FFmpeg 拉流会经本机回环的 HTTP-CONNECT 桥转发到你保存的 SOCKS5 代理；未勾选平台始终直连。若目标 CDN 直连超时或被重置，可开启此项后重新测试。</div></div>' +
  "</div>";
}

function renderTranslatePlatforms(values) {
  const selected = new Set(Array.isArray(values.translate_platforms) ? values.translate_platforms : PLATFORM_TRANSLATE_DEFAULT);
  return '<div class="form-row">' +
    '<div class="label"><div class="name">需要翻译标题的平台</div><div class="code">封面与标题 / 翻译 / translate_platforms</div></div>' +
    '<div class="control"><div class="proxy-platforms translate-platforms">' +
      PLATFORMS.map(p => '<label class="check-inline proxy-platform-option"><input type="checkbox" data-translate-platform="' + esc(p.id) + '"' +
        (selected.has(p.id) ? " checked" : "") + '><span>' + esc(p.label) + "</span></label>").join("") +
    '</div><div class="help">只对勾选平台的直播间标题自动翻译；未勾选平台始终显示原文。默认勾选 SOOP、PandaTV。修改平台范围后保存即可生效。</div></div>' +
  "</div>";
}

function renderCoverCacheInfo() {
  const el = $("#coverCacheStats");
  if (!el) return;
  const data = settingsState.data || {};
  const info = data.cover_cache || {};
  const count = Number(info.count || 0);
  const bytes = Number(info.bytes || 0);
  if (!count) {
    el.textContent = "暂无本地封面缓存（0 个，0 B）";
  } else {
    el.textContent = count + " 个抽帧封面 · " + fmtSize(bytes) + "（" + bytes + " 字节）";
  }
  el.title = String(info.dir || "应用配置目录/covers");
  const btn = $("#btnClearCovers");
  if (btn) {
    btn.disabled = !!state.coverClearBusy;
    btn.textContent = state.coverClearBusy ? "清除中…" : "清除封面缓存";
  }
}

function renderTranslateTestResult() {
  const box = $("#translateTestResult");
  if (!box) return;
  const btn = $("#btnTestTranslate");
  if (btn) {
    btn.disabled = !!state.translateTestBusy;
    btn.textContent = state.translateTestBusy ? "测试中…" : "测试翻译服务";
  }
  if (state.translateTestBusy) {
    box.innerHTML = '<div class="proxy-test-running">正在请求已保存的翻译服务，请稍候…</div>';
    return;
  }
  if (state.translateTestError) {
    box.innerHTML = '<div class="alert bad">' + esc(state.translateTestError) + "</div>";
    return;
  }
  const r = state.translateTestResult;
  if (!r) {
    box.innerHTML = '<div class="proxy-test-empty muted">尚未测试。请先保存翻译服务设置，再点击「测试翻译服务」。</div>';
    return;
  }
  const modeName = r.mode_used === "responses" ? "Responses" : "Chat Completions";
  const requestedName = r.mode_requested === "responses" ? "Responses" : "Chat Completions";
  const compatNote = r.mode_requested && r.mode_used && r.mode_requested !== r.mode_used ? "（请求 " + requestedName + "，自动切换兼容）" : "";
  const stageNote = r.compat_stage === "minimal" ? " · 精简参数兼容重试" : (r.compat_stage === "boost" ? " · 增大输出预算重试" : "");
  box.innerHTML = '<div class="translate-test-result ok">' +
    '<div class="translate-test-row"><span class="muted">原文</span><span>' + esc(r.original || "") + "</span></div>" +
    '<div class="translate-test-row"><span class="muted">译文</span><strong>' + esc(r.translated || "") + "</strong></div>" +
    '<div class="translate-test-meta">模型 ' + esc(r.model || "") + " · 协议 " + esc(modeName) + esc(compatNote) + stageNote +
      " · 耗时 " + esc(String(r.elapsed_ms == null ? "—" : r.elapsed_ms + " ms")) + " · 自动翻译当前" + (r.used_by_auto_translate ? "已开启" : "未开启") +
      (r.endpoint ? "<br>端点 " + esc(r.endpoint) : "") + "</div>" +
    "</div>";
}

function readonlyRow(label, code, id, extraClass, help) {
  return '<div class="form-row">' +
    '<div class="label"><div class="name">' + esc(label) + '</div><div class="code">' + esc(code) + "</div></div>" +
    '<div class="control"><div class="readonly-val' + (extraClass ? " " + extraClass : "") + '" id="' + esc(id) + '">—</div>' +
    (help ? '<div class="help">' + esc(help) + "</div>" : "") + "</div>" +
  "</div>";
}

function renderSecretRow(key, secrets) {
  const meta = SECRET_META[key];
  if (!meta) return "";
  const cfg = !!(secrets && secrets[key] && secrets[key].configured);
  const placeholder = cfg ? "已保存，留空保持不变" : meta.placeholder;
  let input;
  if (meta.kind === "cookie") {
    input = '<textarea id="secret-' + esc(key) + '" class="secret-input masked-input" data-secret="' + esc(key) + '" rows="3" placeholder="' + esc(placeholder) +
      '" autocomplete="off" autocapitalize="off" spellcheck="false" aria-label="' + esc(meta.label) + '"></textarea>';
  } else if (meta.kind === "password") {
    input = '<input id="secret-' + esc(key) + '" class="secret-input" type="password" data-secret="' + esc(key) + '" placeholder="' + esc(placeholder) +
      '" autocomplete="new-password" spellcheck="false" aria-label="' + esc(meta.label) + '">';
  } else {
    input = '<input id="secret-' + esc(key) + '" class="secret-input" type="text" data-secret="' + esc(key) + '" placeholder="' + esc(placeholder) +
      '" autocomplete="off" autocapitalize="off" spellcheck="false" aria-label="' + esc(meta.label) + '">';
  }
  const tools = [];
  if (meta.kind === "cookie") {
    tools.push('<button class="btn sm ghost" type="button" data-toggle-secret="' + esc(key) + '" aria-pressed="false" title="切换输入内容的显示 / 隐藏">显示</button>');
  }
  if (cfg) {
    tools.push('<label class="check-inline" title="勾选后点击「保存修改」，将删除已保存的配置"><input type="checkbox" data-clear="' + esc(key) + '"' +
      (settingsState.clear.has(key) ? " checked" : "") + '><span>清除此配置</span></label>');
  }
  let help = meta.help;
  if (cfg) help += " 已保存的值不会回显；留空保持不变，勾选「清除此配置」并保存可删除。";
  else help += " 当前未配置，填写后保存即可。";
  return '<div class="form-row secret-row">' +
    '<div class="label"><div class="name">' + esc(meta.label) + '<span class="secret-flag' + (cfg ? " on" : "") + '">' + (cfg ? "已配置" : "未配置") +
      '</span></div><div class="code">' + esc(meta.code) + "</div></div>" +
    '<div class="control">' + input +
      (tools.length ? '<div class="secret-tools">' + tools.join("") + "</div>" : "") +
      '<div class="help">' + esc(help) + "</div>" +
    "</div>" +
  "</div>";
}

const PROXY_TEST_STATUS = {
  pull_success: { text: "拉流成功", cls: "ok" },
  offline: { text: "API 可达 · 已下播", cls: "warn" },
  no_stream: { text: "API 可达 · 无可用流", cls: "warn" },
  api_error: { text: "API 可达 · 平台报错", cls: "warn" },
  auth_required: { text: "API 可达 · 需要登录", cls: "warn" },
  transport_failed: { text: "代理或网络失败", cls: "bad" },
  pull_failed: { text: "拉流失败", cls: "bad" },
  signer_failed: { text: "平台签名失败", cls: "bad" },
  no_room: { text: "未配置直播间", cls: "neutral" },
};

function renderProxyTestResult() {
  const box = $("#proxyTestResult");
  if (!box) return;
  const btn = $("#btnTestProxy");
  if (btn) {
    btn.disabled = !!state.proxyTestBusy;
    btn.textContent = state.proxyTestBusy ? "测试中…" : "测试代理与拉流";
  }
  if (state.proxyTestBusy) {
    box.innerHTML = '<div class="proxy-test-running">正在测试已保存的代理与已选平台，请稍候…开播房间还需由 FFmpeg 直连 CDN 拉流约 3 秒。</div>';
    return;
  }
  if (state.proxyTestError) {
    box.innerHTML = '<div class="alert bad">' + esc(state.proxyTestError) + '</div>';
    return;
  }
  const res = state.proxyTestResult;
  if (!res || !Array.isArray(res.results)) {
    box.innerHTML = '<div class="proxy-test-empty muted">尚未测试。请先保存代理地址与平台勾选，再点击「测试代理与拉流」。</div>';
    return;
  }
  if (!res.results.length) {
    box.innerHTML = '<div class="proxy-test-empty muted">没有可测试的平台。</div>';
    return;
  }
  const items = res.results.map(item => {
    const meta = PROXY_TEST_STATUS[item.status] || { text: item.status || "未知结果", cls: "neutral" };
    const stages = [];
    if (item.api_reachable === true) stages.push("平台 API（经代理）可达");
    else if (item.api_reachable === false) stages.push("平台 API（经代理）不可达");
    if (item.live === true) stages.push("已开播");
    else if (item.live === false) stages.push("未开播");
    if (item.stream_resolved === true) stages.push(item.quality_label ? "已解析流地址（" + item.quality_label + "）" : "已解析流地址");
    const pullLabel = item.stream_via_proxy ? "FFmpeg 经代理拉流" : "FFmpeg 直连拉流";
    if (item.pull_ok === true) stages.push(pullLabel + "成功");
    else if (item.pull_ok === false) stages.push(pullLabel + "失败");
    const roomLine = item.room_id != null
      ? '<div class="proxy-test-room">测试直播间：' + esc(item.room_name || ("#" + item.room_id)) + (item.room_url ? ' · <span class="mono">' + esc(item.room_url) + '</span>' : "") + "</div>"
      : "";
    return '<div class="proxy-test-item ' + esc(meta.cls) + '">' +
      '<div class="proxy-test-head"><span class="proxy-test-platform">' + esc(item.label || platformLabel(item.platform)) + '</span>' +
        '<span class="pt-badge ' + esc(meta.cls) + '">' + esc(meta.text) + "</span>" +
        '<span class="proxy-test-mode">API 经代理 · ' + (item.stream_via_proxy ? "流经代理" : "流直连") + '</span></div>' +
      roomLine +
      (stages.length ? '<div class="proxy-test-stages">' + esc(stages.join(" → ")) + "</div>" : "") +
      '<div class="proxy-test-message">' + esc(item.message || "") + "</div>" +
      (item.detail ? '<div class="proxy-test-detail">' + esc(item.detail) + "</div>" : "") +
    "</div>";
  }).join("");
  const ts = Number(res.tested_at);
  const when = isFinite(ts) && ts > 0 ? ' · 测试时间 ' + fmtTime(ts) : "";
  box.innerHTML = '<div class="proxy-test-summary muted">已测试平台：' + esc((res.platforms || res.results.map(r => r.platform)).map(platformLabel).join("、")) + esc(when) + "</div>" +
    '<div class="proxy-test-list">' + items + "</div>";
}

async function testProxy() {
  if (state.proxyTestBusy) return;
  if (settingsState.dirty) {
    toast("请先点击「保存修改」，再测试已保存的代理与平台勾选。", true);
    return;
  }
  state.proxyTestBusy = true;
  state.proxyTestError = "";
  state.proxyTestResult = null;
  renderProxyTestResult();
  try {
    const res = await api("POST", "api/proxy/test", {}, { timeoutMs: 120000 });
    state.proxyTestResult = res;
  } catch (e) {
    state.proxyTestError = (e && e.message) ? e.message : "代理测试失败";
    toast("代理测试失败：" + state.proxyTestError, true);
  } finally {
    state.proxyTestBusy = false;
    renderProxyTestResult();
  }
}

async function clearCoverCache() {
  if (state.coverClearBusy) return;
  if (typeof window.confirm === "function" && !window.confirm("确定清除全部本地抽帧封面缓存吗？直播间会先回退到平台封面图，在播房间之后会按周期重新抽帧。")) return;
  state.coverClearBusy = true;
  renderCoverCacheInfo();
  try {
    const res = await api("DELETE", "api/covers", undefined, { timeoutMs: 30000 });
    if (settingsState.data) settingsState.data.cover_cache = res.cover_cache || { count: 0, bytes: 0, dir: "" };
    renderCoverCacheInfo();
    toast("已清除 " + (res.removed || 0) + " 个封面缓存文件" + (res.freed_bytes ? "，释放 " + fmtSize(res.freed_bytes) : ""), false,
      { title: "封面缓存已清理", source: "设置 · 封面与标题", key: "cover-cache-clear", kind: "ui.action_success" });
    await loadRooms(true);
  } catch (e) {
    toast("清除封面缓存失败：" + ((e && e.message) || "未知错误"), true);
  } finally {
    state.coverClearBusy = false;
    renderCoverCacheInfo();
  }
}

async function testTranslate() {
  if (state.translateTestBusy) return;
  if (settingsState.dirty) {
    toast("请先点击「保存修改」，再测试已保存的翻译服务。", true);
    return;
  }
  state.translateTestBusy = true;
  state.translateTestError = "";
  state.translateTestResult = null;
  renderTranslateTestResult();
  try {
    const res = await api("POST", "api/translate/test", {}, { timeoutMs: 130000 });
    state.translateTestResult = res;
  } catch (e) {
    state.translateTestError = (e && e.message) ? e.message : "翻译服务测试失败";
    toast("翻译服务测试失败：" + state.translateTestError, true);
  } finally {
    state.translateTestBusy = false;
    renderTranslateTestResult();
  }
}

function applySettingsGroup() {
  const group = settingsState.group || "record";
  $$("#settingsNav button").forEach(b => {
    const on = b.dataset.group === group;
    b.classList.toggle("active", on);
    b.setAttribute("aria-selected", on ? "true" : "false");
  });
  $$("#settingsForm .settings-group").forEach(g => {
    g.classList.toggle("active", g.dataset.group === group);
  });
  const sub = settingsState.subgroup || "cover";
  $$("#coverTitleSubnav button").forEach(b => {
    const on = b.dataset.subgroup === sub;
    b.classList.toggle("active", on);
    b.setAttribute("aria-selected", on ? "true" : "false");
  });
  $$("#settingsForm .settings-subgroup").forEach(g => {
    g.classList.toggle("active", g.dataset.subgroup === sub);
  });
}

function renderSettings() {
  const form = $("#settingsForm");
  if (!form) return;
  const data = settingsState.data;
  if (!data) {
    form.innerHTML = '<div class="settings-box"><div class="empty">设置暂不可用，请点击右上角「刷新」重试。</div></div>';
    updateSettingsDirty();
    return;
  }
  const values = normalizedValues(data.values || {});
  const secrets = data.secrets || {};

  // “录像目录与授权”置顶：首次使用先确认录像保存位置，再调整分段、保护与重连参数。
  const directoryBox = '<div class="settings-box settings-storage-box" data-tour="storage-card"><div class="settings-box-title">录像目录与授权</div>' +
      '<div class="form-row"><div class="label"><div class="name">录像保存目录</div><div class="code">录制与存储 / recording_dir</div></div>' +
        '<div class="control"><div class="readonly-val path-val" id="dirRecordings">—</div>' +
        '<div class="help">默认保存在本应用共享目录；也可点击下方按钮，在飞牛系统目录选择器中挑选已有目录并授权读写。目录变更只影响之后的新录制，历史录像仍留在原目录。</div>' +
        '<div class="toolbar mt8 storage-actions">' +
          '<button class="btn sm" type="button" id="btnPickRecordingDir" data-pick-recording-dir>选择录像目录…</button>' +
          '<button class="btn sm ghost" type="button" id="btnResetRecordingDir" data-reset-recording-dir>恢复默认共享目录</button>' +
          '<button class="btn sm ghost" type="button" id="btnRefreshStorage" data-refresh-storage>刷新授权状态</button>' +
        '</div>' +
        '<div class="help storage-message" id="dirStorageMessage" role="status"></div>' +
        '</div></div>' +
      readonlyRow("数据目录", "录制与存储 / data_dir", "dirData", "path-val", "应用配置、数据库与日志的保存位置，不可在此修改。") +
    "</div>";
  const recordHtml = directoryBox +
    SETTINGS_BOXES.map(box => '<div class="settings-box"><div class="settings-box-title">' + esc(box.title) + "</div>" +
      box.fields.map(k => renderValueRow(k, values)).join("") + "</div>").join("");

  const accountsHtml =
    '<p class="group-desc">SOOP 支持账号密码自动登录，并在登录成功或 Cookie 失效时获取新 Cookie 回写保存；抖音、B站、PandaTV 以手动填写 Cookie 为主。Cookie、账号与密码仅在本机加密保存，界面不回显明文，也不会写入日志。</p>' +
    '<div class="settings-box"><div class="settings-box-title">抖音</div>' + renderSecretRow("douyin_cookie", secrets) + "</div>" +
    '<div class="settings-box"><div class="settings-box-title">B站</div>' + renderSecretRow("bilibili_cookie", secrets) + "</div>" +
    '<div class="settings-box"><div class="settings-box-title">SOOP</div>' + renderSecretRow("soop_cookie", secrets) + renderSecretRow("soop_username", secrets) + renderSecretRow("soop_password", secrets) + "</div>" +
    '<div class="settings-box"><div class="settings-box-title">PandaTV</div>' + renderSecretRow("pandatv_cookie", secrets) + "</div>";

  const proxyHtml =
    '<p class="group-desc">这里的代理用于所选平台的 API/元数据请求。FFmpeg 直播流默认直连 CDN；如需应对直连 CDN 超时/重置，可勾选“同时代理所选平台的 FFmpeg 拉流”，仅让所选平台的流经同一个 SOCKS5 代理。</p>' +
    '<div class="settings-box"><div class="settings-box-title">平台请求代理</div>' +
      renderSecretRow("platform_proxy_url", secrets) +
      renderProxyPlatforms(values) +
      '<div class="form-row proxy-test-row"><div class="label"><div class="name">代理与拉流测试</div><div class="code">网络代理 / 测试</div></div>' +
        '<div class="control"><div class="toolbar proxy-test-actions">' +
          '<button class="btn sm" type="button" id="btnTestProxy" data-test-proxy>测试代理与拉流</button>' +
          '<span class="muted proxy-test-hint">使用已保存的代理、平台勾选与拉流方式；每个勾选平台测试一条已配置直播间：先通过代理访问平台 API，开播时再由 FFmpeg 按已保存设置直连 CDN 或经代理试拉，收到有效媒体数据即成功（慢速海外线路可能需要 10–50 秒）。不写入录像。</span>' +
        '</div><div id="proxyTestResult" class="proxy-test-result" role="status" aria-live="polite"></div></div></div>' +
    "</div>" +
    '<div class="settings-box"><div class="settings-box-title">说明</div><p class="about-desc">代理保存后即时生效，只影响之后发起的平台请求和新录制；已开始的录制不受影响。仅勾选的平台走代理，其他平台始终直连。默认只有平台 API 走代理，FFmpeg 拉流始终直连 CDN；若勾选“同时代理所选平台的 FFmpeg 拉流”，所选平台的流会经本机回环桥转发到同一 SOCKS5 代理，会消耗代理流量并增加延迟。FFmpeg 不直接接触代理凭据。</p></div>';

  const coverHtml =
    '<div class="settings-box"><div class="settings-box-title">直播间封面图</div>' +
      renderValueRow("cover_refresh_minutes", values) +
      '<div class="form-row"><div class="label"><div class="name">本地封面缓存</div><div class="code">封面与标题 / 封面图 / cover_cache</div></div>' +
        '<div class="control"><div class="readonly-val" id="coverCacheStats">—</div>' +
          '<div class="help">抽帧封面保存在应用配置数据目录的 covers 子目录中，不上传到云端。清除缓存只删除这些本地抽帧图片，不会删除录像或直播间；清除后直播间先回退到平台封面图。</div>' +
          '<div class="toolbar mt8"><button class="btn sm ghost danger" type="button" id="btnClearCovers" data-clear-covers>清除封面缓存</button></div>' +
        '</div></div>' +
    "</div>" +
    '<div class="settings-box"><div class="settings-box-title">抽帧与兜底规则</div><p class="about-desc">刚添加且尚未开播的直播间：优先显示平台提供的封面图作为兜底；平台未提供时显示占位。开播后：约 <strong>1 分钟 + 随机 0–60 秒</strong> 首次从真实直播流抽一帧画面保存为本地封面；之后每隔上方设置的分钟数 + 随机 0–60 秒再抽一帧替换，直到直播结束。下播后保留最后一张抽帧封面，直到下次开播并抽到新帧再替换。若平台 18+ 内容使用固定默认图、重复图或没有图，开播后的本地抽帧会覆盖它。</p></div>';

  const translateHtml =
    '<p class="group-desc">翻译客户端直接支持 <strong>OpenAI 或任意兼容 OpenAI 的云端/本地模型</strong>（如 OpenAI、DeepSeek、通义千问、智谱、SiliconFlow、OpenRouter、Ollama/vLLM 等兼容网关）。</p>' +
    '<div class="settings-box"><div class="settings-box-title">直播间标题翻译 · 连接与模型</div>' +
      renderValueRow("translate_enabled", values) +
      renderTranslatePlatforms(values) +
      renderValueRow("translate_api_mode", values) +
      renderValueRow("translate_base_url", values) +
      renderValueRow("translate_model", values) +
      renderSecretRow("translate_api_key", secrets) +
      renderValueRow("translate_auth_mode", values) +
      renderValueRow("translate_timeout_secs", values) +
      renderValueRow("translate_use_proxy", values) +
    "</div>" +
    '<div class="settings-box"><div class="settings-box-title">高级兼容性（可选）</div>' +
      renderValueRow("translate_temperature", values) +
      renderValueRow("translate_max_tokens", values) +
      renderValueRow("translate_extra_headers", values) +
      renderValueRow("translate_extra_body", values) +
    "</div>" +
    '<div class="settings-box"><div class="settings-box-title">测试翻译服务</div>' +
      '<p class="about-desc">先用下方按钮验证已保存配置：翻译一条固定英文示例标题并展示协议、端点与耗时，不占用代理测试，也不修改直播间标题。修改设置后请先保存再测试。</p>' +
      '<div class="toolbar proxy-test-actions">' +
        '<button class="btn sm" type="button" id="btnTestTranslate" data-test-translate>测试翻译服务</button>' +
        '<span class="muted proxy-test-hint">仅发送一条示例文本到已保存的供应商；请确认供应商、模型和 Key 可用。</span>' +
      "</div>" +
      '<div id="translateTestResult" class="proxy-test-result" role="status" aria-live="polite"></div>' +
    "</div>" +
    '<div class="settings-box"><div class="settings-box-title">兼容性与译文替换策略</div>' +
      '<p class="about-desc">兼容性：同时支持 Chat Completions 与 Responses；接受普通 JSON、SSE 流式增量、字符串或 content 分片数组；识别 reasoning/refusal 字段；协议端点不可用时自动尝试另一协议；请求被 400/415/422 拒绝时自动回退到不带温度/最大 Tokens/额外参数的最小请求；429/5xx 自动短暂重试；推理模型出现空正文时会增大输出预算重试。默认不发送 temperature 与 max_tokens，避免严格云端模型或推理模型报错。</p>' +
      '<p class="about-desc">替换策略：只有完整响应通过清理与校验后才原子替换显示标题。会去除代码块、前后引号、Markdown、“译文：”等标签、原文回显、解释性前后缀和模型思考块；模型回复“无需翻译/已是中文”或仅回显原文时保留原题；拒绝回答、乱码、空译文、解释性长文或超过 240 字符的结果一律不入库，继续显示原文，5 分钟后重试。原始标题始终保存在房间与录像中，归档路径/目录名不受译文影响。</p></div>';

  const coverTitleHtml =
    '<p class="group-desc">直播间封面与标题增强：开播后从真实直播流定时抽帧保存到本地，替代平台固定/缺失的封面；并可通过 OpenAI 兼容模型把外文直播间标题翻译为中文。</p>' +
    '<div class="settings-subnav" id="coverTitleSubnav" role="tablist" aria-label="封面与标题子项">' +
      '<button type="button" role="tab" data-subgroup="cover" class="active" aria-selected="true">直播间封面图</button>' +
      '<button type="button" role="tab" data-subgroup="translate" aria-selected="false">直播间标题翻译</button>' +
    "</div>" +
    '<div class="settings-subgroup" data-subgroup="cover">' + coverHtml + "</div>" +
    '<div class="settings-subgroup" data-subgroup="translate">' + translateHtml + "</div>";
  const logHtml =
    '<p class="group-desc">App 本机日志只管理飞牛 App 自身：应用、直播间、翻译、远程调度、隧道、审计等本机日志共用下面这一套全局轮转策略；远程 Agent 的日志策略、占用统计与手动清理请到远程主机 → Agent 面板 → 日志设置。顶部“日志”页只查看本机应用、翻译与直播间日志，并保留多区域对比。</p>' +
    renderAppLogOverviewHtml() +
    renderAppLogPolicyCardHtml(values) +
    '<section class="app-log-usage-section" id="logUsageBox">' +
      '<div class="app-log-section-head"><span class="app-log-glyph info">类</span><div class="app-log-section-title"><h3>本机日志类型 · 占用、清理与保存</h3>' +
        '<div class="desc">按类型查看占用、逻辑文件数、当前写入文件与历史归档；明细区域可滚动。清理前会再次确认；审计日志清理不可恢复，并会追加一条手动清理审计记录。保存日志与清理日志只作用于本机文件，不会停止录制或中断服务。</div></div></div>' +
      '<div id="logUsageContent" class="app-log-usage-content" aria-live="polite"><div class="muted app-log-loading">正在读取本机日志占用…</div></div>' +
    "</section>" +
    '<section class="app-log-policy-card app-log-notes-card"><div class="app-log-card-head"><span class="app-log-glyph diag">诊</span><div><h3>诊断与脱敏说明</h3>' +
      '<div class="desc">日志中的 Cookie、密码、Token、Authorization 和 URL 查询参数在追加写入时自动脱敏；顶部日志页仅读取尾部最近内容并按行着色，级别为按内容推断，不是服务端结构化字段。清理不会停止录制或中断服务；保存的 ZIP 由您在飞牛文件管理中自行取用，App 与 Agent 不会自动删除。</div></div></div></section>';

  const remoteHtml =
    '<p class="group-desc">远程录制通过 Hysteria 2（TLS、Salamander 混淆、端口跳跃、Brutal 拥塞控制）把直播录制任务调度到 Linux x86_64 主机。直播解析仍在本机完成，远程 Agent 直连 CDN 录制，本机按序拉取 TS、校验 SHA-256 后通知远程删除，并按累计时长无损合并 MP4。</p>' +
    '<div class="settings-box"><div class="settings-box-title">分段、合并与心跳判定</div>' +
      renderValueRow("remote_segment_minutes", values) +
      renderValueRow("remote_merge_minutes", values) +
      renderValueRow("remote_heartbeat_secs", values) +
      renderValueRow("remote_offline_failures", values) +
      renderValueRow("remote_fallback_after_secs", values) +
    "</div>" +
    '<div class="settings-box"><div class="settings-box-title">新添加远程主机的默认参数</div>' +
      renderValueRow("remote_default_max_recordings", values) +
      renderValueRow("remote_default_min_free_gb", values) +
      renderValueRow("remote_default_brutal_mbps", values) +
      renderValueRow("remote_default_listen_port", values) +
      renderValueRow("remote_default_hop_start", values) +
      renderValueRow("remote_default_hop_end", values) +
      renderValueRow("remote_default_hop_interval_secs", values) +
    "</div>" +
    '<div class="settings-box"><div class="settings-box-title">调度与安全说明</div><p class="about-desc">每台远程主机可单独配置最大并发数、最低剩余空间、Brutal 带宽、监听端口、端口跳跃范围与间隔。新任务只在启用、在线、未满额且磁盘余量充足的主机间选择，优先占用比例最低者；任何主机处于心跳判定期时新任务等待判定结束，无可用主机则本地兜底。所有远程安全凭据均加密保存在应用数据目录，不回显、不写日志。</p></div>';

  const aboutHtml =
    '<div class="settings-box"><div class="settings-box-title">应用信息</div>' +
      readonlyRow("应用名称", "关于 / app", "aboutAppName", "", "") +
      readonlyRow("应用版本", "关于 / version", "aboutVersion", "", "") +
      readonlyRow("运行环境", "关于 / os · arch", "aboutRuntime", "", "") +
      readonlyRow("FFmpeg 版本", "关于 / ffmpeg.version", "aboutFfmpegVersion", "", "来自服务端实际探测结果，只读展示。") +
      readonlyRow("FFmpeg 路径", "关于 / ffmpeg.path", "aboutFfmpegPath", "path-val", "") +
      readonlyRow("ffprobe", "关于 / ffmpeg.ffprobe_available", "aboutFfprobe", "", "用于探测录制时长与文件信息。") +
      readonlyRow("录像目录", "关于 / recordings_dir", "aboutRecordingsDir", "path-val", "") +
      readonlyRow("数据目录", "关于 / data_dir", "aboutDataDir", "path-val", "") +
      readonlyRow("磁盘空间", "关于 / disk", "aboutDisk", "", "") +
    "</div>" +
    '<div class="settings-box"><div class="settings-box-title">说明</div>' +
      '<p class="about-desc">直播录传用于在飞牛 NAS 上本地值守并录制 B站、抖音、SOOP、PandaTV 的直播。开播后直接写入归档目录「平台显示名/主播名/YYYY-MM-DD/主播名_日期_时间_NNN.ts」，每段录满后立即生成下一个序号，并把已完成分段无损转成同名 .mp4。下播停止并保留最后的文件，录像保存在 NAS 本地，不上传云端。</p>' +
      '<p class="about-desc">设置保存后即时生效；分段时长等录制参数对正在进行的录制在下次开始时生效。平台接口可能随时调整，请遵守当地法律法规与平台条款，仅录制有权录制的内容。</p>' +
    "</div>" +
    '<div class="settings-box"><div class="settings-box-title">新手引导</div>' +
      '<div class="form-row"><div class="label"><div class="name">首次使用引导</div><div class="code">关于 / onboarding</div></div>' +
        '<div class="control"><div class="help">重新查看四步新手引导：录像保存目录、添加直播间、概览录制模块、远程主机与风险提示。只重置引导进度，不会修改录像目录、直播间、通知或远程主机配置。</div>' +
          '<div class="toolbar mt8"><button class="btn sm ghost" type="button" id="btnRestartOnboarding" data-restart-onboarding>重新查看新手引导</button></div>' +
        '</div></div>' +
    "</div>";

  form.innerHTML =
    '<div class="settings-group" data-group="record">' + recordHtml + "</div>" +
    '<div class="settings-group" data-group="accounts">' + accountsHtml + "</div>" +
    '<div class="settings-group" data-group="proxy">' + proxyHtml + "</div>" +
    '<div class="settings-group" data-group="remote">' + remoteHtml + "</div>" +
  '<div class="settings-group" data-group="coverTitle">' + coverTitleHtml + "</div>" +
    '<div class="settings-group" data-group="logs">' + logHtml + "</div>" +
    '<div class="settings-group" data-group="about">' + aboutHtml + "</div>";
  applySettingsGroup();
  updateLogPolicyUI();
  loadAppLogStats();
  applySystemInfo();
  renderProxyTestResult();
  renderCoverCacheInfo();
  renderTranslateTestResult();
  updateSettingsDirty();
}

function applySettingsData(data) {
  settingsState.data = data;
  settingsState.loaded = true;
  settingsState.error = "";
  settingsState.clear = new Set();
  settingsState.dirty = false;
  hideSettingsError();
  renderSettings();
  loadAppLogStats();
}

function applyStorageInfo() {
  const st = state.storage;
  const dirEl = $("#dirRecordings");
  const msgEl = $("#dirStorageMessage");
  const pick = $("#btnPickRecordingDir");
  const reset = $("#btnResetRecordingDir");
  const refresh = $("#btnRefreshStorage");
  const busy = !!state.storageBusy;
  if (refresh) refresh.disabled = busy;
  if (!st) {
    if (pick) pick.disabled = true;
    if (reset) reset.disabled = true;
    if (msgEl) {
      msgEl.className = "help storage-message" + (state.storageError ? " storage-error" : "");
      msgEl.textContent = state.storageError ? ("录像目录状态不可用：" + state.storageError) : "正在读取录像目录与授权状态…";
    }
    return;
  }
  if (dirEl) {
    dirEl.textContent = st.recording_dir_display || st.recording_dir || "—";
    dirEl.title = st.recording_dir || "";
  }
  const openapiOk = st.openapi_available === true && !st.openapi_error;
  if (pick) pick.disabled = busy || !openapiOk;
  if (reset) reset.disabled = busy || !st.is_custom;
  if (!msgEl) return;
  const parts = [];
  let cls = "help storage-message";
  if (busy) {
    parts.push("正在处理目录授权，请稍候…");
  } else if (st.is_custom) {
    parts.push("当前使用自定义目录（已由飞牛授权）。");
  } else {
    parts.push("当前使用应用默认共享目录，无需额外授权。");
  }
  if (st.openapi_error) {
    parts.push(String(st.openapi_error));
    cls += " storage-error";
  } else if (openapiOk) {
    const n = Array.isArray(st.authorized_folders) ? st.authorized_folders.length : 0;
    parts.push("飞牛开放 API 可用，当前用户已授权 " + n + " 个目录。更换目录时系统会弹出选择器；若按钮不可用，请从飞牛桌面或飞牛 App 打开本应用。");
  }
  msgEl.className = cls;
  msgEl.textContent = parts.join(" ");
}

async function loadStorage(opts) {
  opts = opts || {};
  try {
    const data = await api("GET", "api/storage");
    if (!data || typeof data !== "object") throw new Error("录像目录信息格式异常");
    state.storage = data;
    state.storageError = "";
    applyStorageInfo();
    applySystemInfo();
    return true;
  } catch (e) {
    state.storageError = (e && e.message) ? e.message : "请求失败";
    applyStorageInfo();
    if (opts.toastError) toast("读取录像目录状态失败：" + state.storageError, true);
    return false;
  }
}

async function pickRecordingDirectory() {
  if (state.storageBusy) return;
  const touring = onboardingTourIsActive();
  const sdk = await hostSdk();
  if (!sdk || typeof sdk.pickUserFile !== "function") {
    const msg = "无法打开目录选择器：请从飞牛桌面或飞牛 App 打开本应用，并确认系统与应用版本支持目录授权。";
    if (touring) { state.onboardingError = msg + " 也可以使用引导气泡中的确认当前目录按钮。"; renderOnboardingTour(); } else toast(msg, true);
    return;
  }
  if (sdk.isStandaloneWeb === true) {
    const msg = "当前是独立浏览器页面，无法直接弹出飞牛目录选择器；请从飞牛桌面或飞牛 App 打开本应用。";
    if (touring) { state.onboardingError = msg + " 也可以使用引导气泡中的确认当前目录按钮。"; renderOnboardingTour(); } else toast(msg, true);
    return;
  }
  state.storageBusy = true;
  applyStorageInfo();
  let result;
  try {
    result = await sdk.pickUserFile({
      directory: true,
      title: "选择录像目录并授权读写",
      okText: "授权并设为录像目录",
      sidebarGroup: ["myFiles", "otherShare", "external", "remote", "favorites", "team"],
    });
  } catch (e) {
    state.storageBusy = false;
    applyStorageInfo();
    const msg = "打开目录选择器失败：" + (e && e.message ? e.message : String(e));
    if (touring) { state.onboardingError = msg; renderOnboardingTour(); } else toast(msg, true);
    return;
  }
  state.storageBusy = false;
  applyStorageInfo();
  if (!result) {
    if (touring) { state.onboardingNotice = "已取消选择，当前录像目录未更改。"; renderOnboardingTour(); }
    return; /* 用户取消 */
  }
  if (result.code !== 0) {
    const msg = "目录选择未完成：" + String(result.msg || "未获得目录授权");
    if (touring) { state.onboardingError = msg; renderOnboardingTour(); } else toast(msg, true);
    return;
  }
  const paths = Array.isArray(result.data) ? result.data : (typeof result.data === "string" ? [result.data] : []);
  const selected = String(paths[0] || "").trim();
  if (!selected) {
    const msg = "没有返回已授权目录，请重新选择并在系统弹窗中确认授权。";
    if (touring) { state.onboardingError = msg; renderOnboardingTour(); } else toast(msg, true);
    return;
  }
  state.storageBusy = true;
  applyStorageInfo();
  try {
    const res = await api("PUT", "api/storage/recording-dir", { path: selected });
    state.storage = res;
    state.storageError = "";
    if (touring) await onboardingAfterDirectoryChanged();
    else {
      toast((res && res.message) || "录像目录已更新");
      await loadHealth().catch(() => {});
    }
  } catch (e) {
    const msg = "设置录像目录失败：" + (e && e.message ? e.message : String(e));
    if (onboardingTourIsActive()) { state.onboardingError = msg; renderOnboardingTour(); } else toast(msg, true);
  } finally {
    state.storageBusy = false;
    applyStorageInfo();
    applySystemInfo();
  }
}

async function resetRecordingDirectory() {
  if (state.storageBusy) return;
  const touring = onboardingTourIsActive();
  if (!state.storage || !state.storage.is_custom) {
    if (touring) { state.onboardingNotice = "当前已经是默认共享录像目录。"; renderOnboardingTour(); } else toast("当前已经是默认共享录像目录");
    return;
  }
  if (!confirm("确定恢复默认共享录像目录吗？\n\n只影响之后的新录制；已经存在的历史录像会保留在原目录，不会自动移动或删除。")) return;
  state.storageBusy = true;
  applyStorageInfo();
  try {
    const res = await api("DELETE", "api/storage/recording-dir");
    state.storage = res;
    state.storageError = "";
    if (touring) await onboardingAfterDirectoryChanged();
    else {
      toast((res && res.message) || "已恢复默认共享录像目录");
      await loadHealth().catch(() => {});
    }
  } catch (e) {
    const msg = "恢复默认目录失败：" + (e && e.message ? e.message : String(e));
    if (onboardingTourIsActive()) { state.onboardingError = msg; renderOnboardingTour(); } else toast(msg, true);
  } finally {
    state.storageBusy = false;
    applyStorageInfo();
    applySystemInfo();
  }
}

/* ------------------------------ 真实页面高亮新手引导 ------------------------------ */
/* 不再复制页面或显示大弹窗：自动进入真实视图，用遮罩缺口、高亮框和气泡讲解。 */
const ONBOARDING_TOUR = { active: false, step: 1, phase: 0, seq: 0, openedModal: false };

function onboardingTourIsActive() {
  return ONBOARDING_TOUR.active && !!(state.onboarding && state.onboarding.status === "pending");
}

function onboardingTourFeedbackHtml() {
  return (state.onboardingError ? '<div class="tour-feedback bad" role="alert"><b>操作未完成：</b>' + esc(state.onboardingError) + "</div>" : "") +
    (state.onboardingNotice ? '<div class="tour-feedback info" role="status">' + esc(state.onboardingNotice) + "</div>" : "");
}

function onboardingTourDirectoryStatus() {
  const ob = state.onboarding || {};
  const st = state.storage;
  const confirmed = ob.directory_confirmed === true;
  if (!st) {
    return state.storageError
      ? '<div class="tour-dir-box bad"><b>读取录像目录状态失败：</b>' + esc(state.storageError) + "</div>"
      : '<div class="tour-dir-box loading"><span class="spinner" aria-hidden="true"></span>正在读取真实录像目录状态…</div>';
  }
  const shown = String(st.recording_dir_display || st.recording_dir || "—");
  const kind = st.is_custom ? "自定义目录（飞牛已授权）" : "默认共享目录（无需额外授权）";
  let html = '<div class="tour-dir-box"><div class="tour-dir-caption">真实当前录像目录</div><code class="tour-dir-path">' + esc(shown) + '</code><div class="tour-dir-kind">' + esc(kind) + "</div></div>";
  if (confirmed) {
    html += '<div class="tour-confirmed" role="status"><span aria-hidden="true">✓</span><div><b>目录已确认，可以继续</b><div>' + esc(ob.directory_path || shown) + "</div></div></div>";
  }
  return html;
}

function onboardingTourTooltipData(step, phase) {
  const ob = state.onboarding || {};
  const busy = state.onboardingBusy === true || state.onboardingDirBusy === true || state.storageBusy === true;
  const feedback = onboardingTourFeedbackHtml();
  const disabled = busy ? " disabled" : "";
  if (step === 1) {
    const confirmed = ob.directory_confirmed === true;
    const st = state.storage;
    let body = '<p class="tour-lead">直播录像会保存到下方真实设置页高亮的目录。请直接在真实卡片中点击“选择录像目录…”或“恢复默认共享目录”，也可以使用下面的确认按钮。</p>' + onboardingTourDirectoryStatus() + feedback;
    let actions = "";
    if (st && !confirmed) {
      const isCustom = st.is_custom === true;
      actions += '<button type="button" class="btn tour-next-btn" data-tour-confirm-current' + disabled + '>' + (isCustom ? "确认使用当前已配置目录" : "确认使用默认共享目录") + '</button>';
    }
    if (state.storageError && !st) actions += '<button type="button" class="btn ghost" data-tour-retry-storage' + disabled + '>重新读取状态</button>';
    actions += '<button type="button" class="btn ghost tour-next-btn" data-tour-next' + (confirmed && !busy ? "" : " disabled") + '>下一步</button>';
    return {
      eyebrow: "第 1 / 4 步 · 必须完成", title: "先设置录像保存目录", placement: "bottom", interactive: true, body, actions,
      note: "此步骤不可跳过；Esc 和点击空白处不会关闭。",
    };
  }
  if (step === 2 && phase === 0) {
    return {
      eyebrow: "第 2 / 4 步 · 1 / 2", title: "从这里添加直播间", placement: "bottom", interactive: false,
      body: '<p class="tour-lead">高亮的是真实直播间页面右上角的蓝色“＋ 添加直播间”按钮。点击后会打开实际的添加直播间窗口。</p>' +
        '<div class="tour-points"><div><b>①</b> 粘贴直播间标准长链接</div><div><b>②</b> 选择画质、本机或远程录制，可填备注名</div><div><b>③</b> 点击添加，弹窗内会显示真实结果</div></div>' +
        '<p class="tour-small">支持 SOOP、PandaTV、B站、抖音长链接；B站/抖音分享短链请改用标准长链接。</p>' + feedback,
      actions: '<button type="button" class="tour-skip" data-tour-skip' + disabled + '>跳过引导</button><button type="button" class="btn ghost" data-tour-back' + disabled + '>上一步</button><button type="button" class="btn tour-next-btn" data-tour-next' + disabled + '>下一步：查看添加窗口</button>',
    };
  }
  if (step === 2 && phase === 1) {
    return {
      eyebrow: "第 2 / 4 步 · 2 / 2", title: "在真实窗口里填写直播间信息", placement: "right", interactive: false,
      body: '<p class="tour-lead">现在打开的就是实际的“添加直播间”弹窗。填写顺序：</p>' +
        '<div class="tour-points"><div><b>①</b> 在“直播间地址”粘贴标准长链接</div><div><b>②</b> 选择录制画质、本机或远程录制，可填写备注名</div><div><b>③</b> 点击蓝色“添加”按钮，结果会显示在弹窗内</div></div>' +
        '<p class="tour-small">这一步只展示真实窗口，不会写入测试直播间；不需要实际提交。支持四平台长链接，短链请改用标准长链接。</p>' + feedback,
      actions: '<button type="button" class="tour-skip" data-tour-skip' + disabled + '>跳过引导</button><button type="button" class="btn ghost" data-tour-back' + disabled + '>上一步</button><button type="button" class="btn tour-next-btn" data-tour-next' + disabled + '>下一步：查看概览</button>',
    };
  }
  if (step === 3 && phase === 0) {
    return {
      eyebrow: "第 3 / 4 步 · 1 / 2", title: "正在录制", placement: "right", interactive: false,
      body: '<p class="tour-lead">高亮的是真实概览页的“正在录制”模块：</p>' +
        '<div class="tour-points plain"><div>· 显示此刻正在进行中的录制任务和实时状态</div><div>· 直播间开播并成功起录后会出现在这里</div><div>· 当前没有任务时显示“暂无进行中的录制”</div></div>' + feedback,
      actions: '<button type="button" class="tour-skip" data-tour-skip' + disabled + '>跳过引导</button><button type="button" class="btn ghost" data-tour-back' + disabled + '>上一步</button><button type="button" class="btn tour-next-btn" data-tour-next' + disabled + '>下一步：历史录制</button>',
    };
  }
  if (step === 3 && phase === 1) {
    return {
      eyebrow: "第 3 / 4 步 · 2 / 2", title: "历史录制", placement: "left", interactive: false,
      body: '<p class="tour-lead">高亮的是真实概览页的“历史录制”模块：</p>' +
        '<div class="tour-points plain"><div>· 显示已经完成或结束的录像记录</div><div>· 按主播与日期合并，包含开始时间、时长、大小</div><div>· 可播放录像、打开所在目录，或删除不需要的记录</div></div>' + feedback,
      actions: '<button type="button" class="tour-skip" data-tour-skip' + disabled + '>跳过引导</button><button type="button" class="btn ghost" data-tour-back' + disabled + '>上一步</button><button type="button" class="btn tour-next-btn" data-tour-next' + disabled + '>下一步：远程主机</button>',
    };
  }
  const enabled = state.remoteFeatureEnabled === true;
  return {
    eyebrow: "第 4 / 4 步 · 风险提示", title: enabled ? "远程主机与使用风险" : "远程主机是可选功能，请先了解风险", placement: "bottom", interactive: false,
    body: '<p class="tour-lead">' + (enabled ? "远程功能当前已启用，高亮的是真实远程主机页面。请继续注意以下使用边界：" : "不启用远程主机也可以在本机正常检测开播并录制。高亮的是真实远程主机页面的风险确认区域；本引导不会替你勾选同意或点击启用。") + '</p>' +
      '<div class="tour-points compact"><div>· <b>资源：</b>持续消耗远程 CPU、内存、磁盘、上行带宽和公网流量</div><div>· <b>权限：</b>安装需 root，会注册 systemd、写防火墙规则并占用 UDP 端口</div><div>· <b>凭据：</b>Agent Token、TLS 私钥、认证密码、配对码须妥善保管</div><div>· <b>数据：</b>远程暂存 TS；强制删除可能丢失未拉回分段，删除配置不卸载远端程序</div></div>' +
      (enabled
        ? '<p class="tour-small">请继续遵守以上使用边界；停用或删除主机前，请确认没有正在进行的远程任务。</p>'
        : '<p class="tour-small">如需要启用，请在引导结束后于本页真实风险确认中自行勾选并点击“启用远程主机”。</p>') + feedback,
    actions: '<button type="button" class="tour-skip" data-tour-skip' + disabled + '>跳过引导</button><button type="button" class="btn ghost" data-tour-back' + disabled + '>上一步</button><button type="button" class="btn tour-next-btn" data-tour-complete' + disabled + '>完成引导</button>',
  };
}

function onboardingTourTarget() {
  if (ONBOARDING_TOUR.step === 1) return $('[data-tour="storage-card"]');
  if (ONBOARDING_TOUR.step === 2) return ONBOARDING_TOUR.phase === 0 ? $("#btnOpenAddRoom") : $("#addRoomModal .add-room-dialog");
  if (ONBOARDING_TOUR.step === 3) return $(ONBOARDING_TOUR.phase === 0 ? '[data-tour="recording-panel"]' : '[data-tour="history-panel"]');
  if (state.remoteFeatureEnabled !== true) {
    return $("#remoteOnboarding .remote-onboarding-risk") || $("#remoteOnboarding .remote-onboarding-card") || $("#remoteOnboarding");
  }
  return $("#remoteMain .remote-head-card") || $("#remoteMain");
}

function onboardingWaitForTarget(selector, timeoutMs) {
  return new Promise(resolve => {
    const started = Date.now();
    const check = () => {
      const el = $(selector);
      if (el && el.getClientRects().length > 0) { resolve(el); return; }
      if (Date.now() - started >= (timeoutMs || 1800)) { resolve(null); return; }
      requestAnimationFrame(check);
    };
    requestAnimationFrame(check);
  });
}

async function onboardingPrepareTourView(step, phase) {
  if (step === 1) {
    settingsState.group = "record";
    if (!switchView("settings")) return false;
    if (!settingsState.loaded) await loadSettings({});
    applySettingsGroup();
    return !!(await onboardingWaitForTarget('[data-tour="storage-card"]', 2200));
  }
  if (step === 2) {
    if (!switchView("rooms")) return false;
    if (phase === 1) {
      const modal = $("#addRoomModal");
      if (modal && modal.hidden) { openAddRoomModal({ fromTour: true }); ONBOARDING_TOUR.openedModal = true; }
      return !!(await onboardingWaitForTarget("#addRoomModal .add-room-dialog", 1400));
    }
    if (ONBOARDING_TOUR.openedModal || ($("#addRoomModal") && !$("#addRoomModal").hidden)) { closeAddRoomModal(); ONBOARDING_TOUR.openedModal = false; }
    return !!(await onboardingWaitForTarget("#btnOpenAddRoom", 1600));
  }
  if (step === 3) {
    if (!switchView("home")) return false;
    return !!(await onboardingWaitForTarget(phase === 0 ? '[data-tour="recording-panel"]' : '[data-tour="history-panel"]', 1800));
  }
  if (step === 4) {
    if (!switchView("remote")) return false;
    await loadRemoteHosts({ toastError: false, force: true }).catch(() => {});
    if (state.remoteFeatureEnabled !== true) {
      if (await onboardingWaitForTarget("#remoteOnboarding .remote-onboarding-risk", 1800)) return true;
      return !!(await onboardingWaitForTarget("#remoteOnboarding .remote-onboarding-card", 1600));
    }
    return !!(await onboardingWaitForTarget("#remoteMain .remote-head-card", 1800));
  }
  return false;
}

function onboardingTourScrollTarget(target, tip) {
  if (!target) return;
  if (target.closest && target.closest(".modal-mask")) return;
  const W = window.innerWidth, H = window.innerHeight;
  const r = target.getBoundingClientRect();
  const th = tip ? tip.getBoundingClientRect().height : 0;
  if (W <= 760) {
    const topMargin = 12;
    const tooltipTop = H - (th || 280) - 12;
    const bottomLimit = Math.max(topMargin + 120, tooltipTop - 14);
    const available = bottomLimit - topMargin;
    const desiredTop = r.height <= available ? topMargin + Math.max(0, (available - r.height) / 2) : topMargin;
    const delta = r.top - desiredTop;
    if (Math.abs(delta) > 1) window.scrollBy(0, delta);
  } else {
    const margin = 18;
    if (r.top < margin || r.bottom > H - margin) {
      const desiredTop = Math.max(margin, (H - Math.min(r.height, H - 2 * margin)) / 2);
      window.scrollBy(0, r.top - desiredTop);
    }
  }
}

function onboardingTourPosition() {
  if (!onboardingTourIsActive()) return;
  const target = onboardingTourTarget();
  const root = $("#onboardingRoot");
  const tip = $("#tourTooltip");
  if (!target || !root || root.hidden || !tip) return;
  const W = window.innerWidth, H = window.innerHeight;
  const r = target.getBoundingClientRect();
  if (r.width < 1 || r.height < 1) return;
  const pad = 8;
  const l = Math.max(0, Math.round(r.left - pad));
  const t = Math.max(0, Math.round(r.top - pad));
  const rr = Math.min(W, Math.round(r.right + pad));
  const bb = Math.min(H, Math.round(r.bottom + pad));
  const sh = { top: $(".tour-shade-top", root), bottom: $(".tour-shade-bottom", root), left: $(".tour-shade-left", root), right: $(".tour-shade-right", root) };
  if (sh.top) { sh.top.style.cssText = "left:0;top:0;width:" + W + "px;height:" + t + "px"; }
  if (sh.bottom) { sh.bottom.style.cssText = "left:0;top:" + bb + "px;width:" + W + "px;height:" + Math.max(0, H - bb) + "px"; }
  if (sh.left) { sh.left.style.cssText = "left:0;top:" + t + "px;width:" + l + "px;height:" + Math.max(0, bb - t) + "px"; }
  if (sh.right) { sh.right.style.cssText = "left:" + rr + "px;top:" + t + "px;width:" + Math.max(0, W - rr) + "px;height:" + Math.max(0, bb - t) + "px"; }
  const ring = $("#tourHighlight");
  if (ring) {
    ring.style.left = l + "px"; ring.style.top = t + "px"; ring.style.width = Math.max(0, rr - l) + "px"; ring.style.height = Math.max(0, bb - t) + "px";
    ring.style.borderRadius = (target.closest(".add-room-dialog") ? 17 : target.classList.contains("settings-storage-box") ? 15 : 13) + "px";
  }
  if (W <= 760) {
    tip.style.left = "12px"; tip.style.right = "12px"; tip.style.width = "auto"; tip.style.top = "auto";
    tip.style.bottom = "calc(12px + env(safe-area-inset-bottom))";
    tip.dataset.placement = "sheet";
    return;
  }
  const tw = tip.offsetWidth, th = tip.offsetHeight, gap = 14, margin = 12;
  const clamp = (v, a, b) => Math.max(a, Math.min(b, v));
  const candidates = {
    right: () => ({ left: r.right + gap, top: clamp(r.top + 8, margin, H - th - margin), fits: r.right + gap + tw <= W - margin }),
    left: () => ({ left: r.left - gap - tw, top: clamp(r.top + 8, margin, H - th - margin), fits: r.left - gap - tw >= margin }),
    bottom: () => ({ left: clamp(r.left + Math.min(36, Math.max(0, r.width - tw) / 2), margin, W - tw - margin), top: r.bottom + gap, fits: r.bottom + gap + th <= H - margin }),
    top: () => ({ left: clamp(r.left + Math.min(36, Math.max(0, r.width - tw) / 2), margin, W - tw - margin), top: r.top - gap - th, fits: r.top - gap - th >= margin }),
  };
  const pref = tip.dataset.placementPref || "bottom";
  const order = pref === "right" ? ["right", "left", "bottom", "top"] : pref === "left" ? ["left", "right", "bottom", "top"] : ["bottom", "top", "right", "left"];
  let chosen = null, chosenKey = "";
  for (const key of order) { const c = candidates[key](); if (c.fits) { chosen = c; chosenKey = key; break; } }
  if (!chosen) { chosen = candidates.bottom(); chosenKey = "bottom"; chosen.left = clamp(chosen.left, margin, Math.max(margin, W - tw - margin)); chosen.top = clamp(chosen.top, margin, Math.max(margin, H - th - margin)); }
  tip.style.left = Math.round(chosen.left) + "px"; tip.style.right = "auto"; tip.style.top = Math.round(chosen.top) + "px"; tip.style.bottom = "auto"; tip.style.width = "";
  tip.dataset.placement = chosenKey;
}

function renderOnboardingTour(opts) {
  opts = opts || {};
  const root = $("#onboardingRoot");
  if (!root) return;
  if (!onboardingTourIsActive()) {
    root.hidden = true; root.innerHTML = ""; root.className = "onboarding-root";
    return;
  }
  const target = onboardingTourTarget();
  if (!target) {
    root.hidden = true;
    setTimeout(() => { if (onboardingTourIsActive()) renderOnboardingTour({ scroll: true }); }, 220);
    return;
  }
  const d = onboardingTourTooltipData(ONBOARDING_TOUR.step, ONBOARDING_TOUR.phase);
  root.className = "onboarding-root tour-root" + (d.interactive ? " tour-interactive" : "");
  root.innerHTML =
    '<div class="tour-shade tour-shade-top"></div><div class="tour-shade tour-shade-bottom"></div><div class="tour-shade tour-shade-left"></div><div class="tour-shade tour-shade-right"></div>' +
    '<div class="tour-highlight" id="tourHighlight" aria-hidden="true"></div>' +
    '<div class="tour-tooltip" id="tourTooltip" role="dialog" aria-labelledby="tourTitle" tabindex="-1" data-placement-pref="' + esc(d.placement) + '">' +
      '<div class="tour-tip-head"><span class="tour-brand"><img src="static/app-icon.png" alt="" width="20" height="20"><span>直播录传 · 新手引导</span></span><span class="tour-step-badge">' + esc(d.eyebrow) + '</span></div>' +
      '<div class="tour-tip-scroll"><h2 id="tourTitle">' + esc(d.title) + '</h2><div class="tour-tip-body">' + d.body + '</div>' + (d.note ? '<div class="tour-lock-note">' + esc(d.note) + '</div>' : "") + '</div>' +
      '<div class="tour-tip-actions">' + d.actions + '</div>' +
    '</div>';
  root.hidden = false;
  const tip = $("#tourTooltip");
  if (opts.scroll) onboardingTourScrollTarget(target, tip);
  onboardingTourPosition();
  try { if (tip) tip.focus({ preventScroll: true }); } catch (e) {}
}

async function onboardingSetTour(step, phase, opts) {
  if (!onboardingTourIsActive()) return;
  const seq = ++ONBOARDING_TOUR.seq;
  if (!(opts && opts.keepModal) && ONBOARDING_TOUR.phase === 1 && ONBOARDING_TOUR.step === 2 && (step !== 2 || phase !== 1)) {
    if ($("#addRoomModal") && !$("#addRoomModal").hidden) closeAddRoomModal();
    ONBOARDING_TOUR.openedModal = false;
  }
  ONBOARDING_TOUR.step = Math.max(1, Math.min(4, Number(step) || 1));
  ONBOARDING_TOUR.phase = Number(phase) || 0;
  const root = $("#onboardingRoot");
  if (root) { root.hidden = true; root.innerHTML = ""; }
  const ok = await onboardingPrepareTourView(ONBOARDING_TOUR.step, ONBOARDING_TOUR.phase);
  if (seq !== ONBOARDING_TOUR.seq || !onboardingTourIsActive()) return;
  if (!ok) state.onboardingError = "未能定位到实际页面中的引导目标，请稍后重试或刷新页面。";
  renderOnboardingTour({ scroll: true });
}

function closeOnboardingGuide(view) {
  if (view) state.onboarding = view;
  state.onboardingError = "";
  state.onboardingNotice = "";
  ONBOARDING_TOUR.active = false;
  ONBOARDING_TOUR.seq += 1;
  ONBOARDING_TOUR.openedModal = false;
  try { if ($("#addRoomModal") && !$("#addRoomModal").hidden) closeAddRoomModal(); } catch (e) {}
  const root = $("#onboardingRoot");
  if (root) { root.hidden = true; root.innerHTML = ""; root.className = "onboarding-root"; }
  document.body.classList.remove("onboarding-open");
}

async function onboardingRetryStorage() {
  if (state.onboardingDirBusy) return;
  state.onboardingError = "";
  state.onboardingNotice = "";
  state.storageError = "";
  state.onboardingDirBusy = true;
  renderOnboardingTour();
  const ok = await loadStorage({});
  if (!ok) state.onboardingError = "读取录像目录状态失败：" + (state.storageError || "未知错误");
  state.onboardingDirBusy = false;
  renderOnboardingTour({ scroll: true });
}

async function onboardingConfirmCurrentDirectory() {
  if (state.onboardingDirBusy || state.storageBusy) return;
  state.onboardingDirBusy = true;
  state.onboardingError = "";
  state.onboardingNotice = "";
  renderOnboardingTour();
  try {
    const d = await api("POST", "api/onboarding/directory/confirm", {});
    state.onboarding = d.onboarding;
    await loadStorage({}).catch(() => {});
  } catch (e) {
    state.onboardingError = "确认录像目录失败：" + ((e && e.message) || String(e));
  } finally {
    state.onboardingDirBusy = false;
    if (onboardingTourIsActive()) renderOnboardingTour({ scroll: true });
  }
}

async function onboardingAfterDirectoryChanged() {
  if (!(onboardingTourIsActive() && Number(state.onboarding && state.onboarding.current_step) === 1)) return;
  try {
    const d = await api("POST", "api/onboarding/directory/confirm", {});
    state.onboarding = d.onboarding;
    state.onboardingError = "";
    state.onboardingNotice = "";
    await loadHealth().catch(() => {});
  } catch (e) {
    state.onboardingError = "目录已更新，但新手引导确认失败：" + ((e && e.message) || String(e));
  }
  // 实际设置函数的 finally 还会更新卡片忙碌状态，下一帧再定位气泡。
  setTimeout(() => { if (onboardingTourIsActive()) renderOnboardingTour(); }, 0);
}

async function onboardingTourNext() {
  if (!onboardingTourIsActive() || state.onboardingBusy || state.onboardingDirBusy || state.storageBusy) return;
  const step = ONBOARDING_TOUR.step, phase = ONBOARDING_TOUR.phase;
  if (step === 1) {
    if (!(state.onboarding && state.onboarding.directory_confirmed)) return;
    await onboardingTourGoTo(2, 0); return;
  }
  if (step === 2 && phase === 0) { await onboardingSetTour(2, 1); return; }
  if (step === 2 && phase === 1) { await onboardingTourGoTo(3, 0); return; }
  if (step === 3 && phase === 0) { await onboardingSetTour(3, 1); return; }
  if (step === 3 && phase === 1) { await onboardingTourGoTo(4, 0); }
}

async function onboardingTourBack() {
  if (!onboardingTourIsActive() || state.onboardingBusy || state.onboardingDirBusy) return;
  const step = ONBOARDING_TOUR.step, phase = ONBOARDING_TOUR.phase;
  if (step === 2 && phase === 1) { await onboardingSetTour(2, 0); return; }
  if (step === 2) { await onboardingTourGoTo(1, 0); return; }
  if (step === 3 && phase === 1) { await onboardingSetTour(3, 0); return; }
  if (step === 3) { await onboardingTourGoTo(2, 0); return; }
  if (step === 4) { await onboardingTourGoTo(3, 1); }
}

async function onboardingTourGoTo(target, phase) {
  if (state.onboardingBusy || state.onboardingDirBusy) return;
  state.onboardingBusy = true;
  state.onboardingError = "";
  state.onboardingNotice = "";
  renderOnboardingTour();
  try {
    const d = await api("POST", "api/onboarding/step", { to: target });
    state.onboarding = d.onboarding;
    state.onboardingBusy = false;
    await onboardingSetTour(target, phase);
  } catch (e) {
    state.onboardingBusy = false;
    state.onboardingError = (e && e.message) || "切换引导步骤失败";
    if (onboardingTourIsActive()) renderOnboardingTour();
  }
}

async function onboardingSkip() {
  const ob = state.onboarding;
  if (!ob || state.onboardingBusy || state.onboardingDirBusy || Number(ob.current_step) <= 1) return;
  state.onboardingBusy = true;
  state.onboardingError = "";
  state.onboardingNotice = "";
  renderOnboardingTour();
  try {
    const d = await api("POST", "api/onboarding/skip", {});
    state.onboardingBusy = false;
    closeOnboardingGuide(d.onboarding);
  } catch (e) {
    state.onboardingBusy = false;
    state.onboardingError = (e && e.message) || "跳过引导失败";
    if (onboardingTourIsActive()) renderOnboardingTour();
  }
}

async function onboardingComplete() {
  if (!state.onboarding || state.onboardingBusy || state.onboardingDirBusy) return;
  state.onboardingBusy = true;
  state.onboardingError = "";
  state.onboardingNotice = "";
  renderOnboardingTour();
  try {
    const d = await api("POST", "api/onboarding/complete", {});
    state.onboardingBusy = false;
    closeOnboardingGuide(d.onboarding);
  } catch (e) {
    state.onboardingBusy = false;
    state.onboardingError = (e && e.message) || "完成引导失败";
    if (onboardingTourIsActive()) renderOnboardingTour();
  }
}

async function initOnboardingGuide(attempt) {
  try {
    const d = await api("GET", "api/onboarding");
    state.onboarding = d.onboarding || null;
    if (!state.onboarding || state.onboarding.status !== "pending") return;
    await loadStorage({});
    ONBOARDING_TOUR.active = true;
    await onboardingSetTour(Number(state.onboarding.current_step) || 1, 0);
  } catch (e) {
    const n = Number(attempt) || 0;
    if (n < 6) setTimeout(() => { initOnboardingGuide(n + 1); }, 1500);
  }
}

async function restartOnboardingFromAbout() {
  if (!confirm("重新查看新手引导？\n\n只会重新开始引导进度，不会修改录像目录、直播间、通知或远程主机设置。第一步仍需确认录像保存目录。")) return;
  try {
    const d = await api("POST", "api/onboarding/restart", {});
    state.onboarding = d.onboarding;
    state.onboardingError = "";
    state.onboardingNotice = "";
    await loadStorage({});
    ONBOARDING_TOUR.active = true;
    await onboardingSetTour(1, 0);
  } catch (e) {
    toast("无法重新查看新手引导：" + ((e && e.message) || String(e)), true);
  }
}

/* 旧名称保留为统一渲染入口，供真实目录操作后的状态更新调用。 */
function renderOnboarding() {
  if (onboardingTourIsActive()) renderOnboardingTour();
}

async function loadSettings(opts) {
  opts = opts || {};
  const seq = ++settingsSeq;
  try {
    const data = await api("GET", "api/settings");
    if (seq !== settingsSeq) return true;
    if (!data || typeof data !== "object" || !data.values) throw new Error("设置数据格式异常");
    applySettingsData(data);
    loadStorage({ toastError: false });
    loadSystemInfo();
    return true;
  } catch (e) {
    if (seq !== settingsSeq) return true;
    const msg = (e && e.message) ? e.message : "请求失败";
    if (opts.silentError && settingsState.loaded) return false;
    settingsState.data = null;
    settingsState.loaded = false;
    settingsState.dirty = false;
    settingsState.error = msg;
    showSettingsError("读取设置失败：" + msg);
    const form = $("#settingsForm");
    if (form) {
      form.innerHTML = '<div class="settings-box"><div class="empty">读取设置失败：' + esc(msg) +
        '<div class="mt12"><button class="btn sm" type="button" data-settings-retry="1">重试</button></div></div></div>';
    }
    updateSettingsDirty();
    if (opts.toastError) toast("读取设置失败：" + msg, true);
    return false;
  }
}

function updateSettingsDirty() {
  const btn = $("#btnSaveSettings");
  const hint = $("#settingsDirtyHint");
  let dirty = false;
  if (settingsState.loaded && settingsState.data) {
    const orig = normalizedValues(settingsState.data.values || {});
    $$("#settingsForm [data-value]").forEach(el => {
      if (dirty) return;
      const key = el.dataset.value;
      const meta = VALUE_META[key];
      if (!meta) return;
      const ov = orig[key];
      if (meta.type === "bool") {
        if (!!el.checked !== !!ov) dirty = true;
      } else if (meta.type === "select") {
        if (String(el.value) !== String(ov)) dirty = true;
      } else if (meta.type === "text" || meta.type === "textarea") {
        if (String(el.value == null ? "" : el.value).trim() !== String(ov == null ? "" : ov).trim()) dirty = true;
      } else if (meta.type === "optional_number") {
        const rawOpt = String(el.value == null ? "" : el.value).trim();
        const ovOpt = (ov === null || ov === undefined || ov === "") ? null : Number(ov);
        if (rawOpt === "") {
          if (ovOpt !== null) dirty = true;
        } else {
          const nOpt = Number(rawOpt);
          if (!isFinite(nOpt) || ovOpt === null || nOpt !== ovOpt) dirty = true;
        }
      } else {
        const raw = String(el.value).trim();
        if (raw === "") {
          if (String(ov) !== "") dirty = true;
        } else {
          const n = Number(raw);
          if (!isFinite(n) || n !== Number(ov)) dirty = true;
        }
      }
    });
    if (!dirty) {
      $$("#settingsForm [data-secret]").forEach(el => {
        if (String(el.value || "").trim() !== "") dirty = true;
      });
    }
    const curProxy = $$("#settingsForm [data-proxy-platform]:checked").map(el => el.dataset.proxyPlatform).sort();
    const origProxy = (Array.isArray(orig.platform_proxy_platforms) ? orig.platform_proxy_platforms : PLATFORM_PROXY_DEFAULT).slice().sort();
    if (curProxy.join("|") !== origProxy.join("|")) dirty = true;
    const streamToggle = $("#chkProxyStreams");
    if (streamToggle && !!streamToggle.checked !== !!orig.platform_proxy_streams) dirty = true;
    const curTrans = $$("#settingsForm [data-translate-platform]:checked").map(el => el.dataset.translatePlatform).sort();
    const origTrans = (Array.isArray(orig.translate_platforms) ? orig.translate_platforms : PLATFORM_TRANSLATE_DEFAULT).slice().sort();
    if (curTrans.join("|") !== origTrans.join("|")) dirty = true;
    if (settingsState.clear.size > 0) dirty = true;
  }
  settingsState.dirty = dirty;
  if (btn) {
    btn.disabled = !dirty || settingsState.saving || !settingsState.loaded;
    btn.textContent = settingsState.saving ? "保存中…" : "保存修改";
  }
  if (hint) hint.hidden = !dirty;
  syncSticky();
}

function onClearToggle(box) {
  const key = box.dataset.clear;
  const input = findSecretInput(key);
  const toggle = findSecretToggle(key);
  if (box.checked) {
    settingsState.clear.add(key);
    if (input) { input.value = ""; input.disabled = true; }
    if (toggle) toggle.disabled = true;
  } else {
    settingsState.clear.delete(key);
    if (input) input.disabled = false;
    if (toggle) toggle.disabled = false;
  }
  updateSettingsDirty();
}

function onSettingsInput(e) {
  const t = e.target;
  if (!t || !t.dataset) return;
  if (t.dataset.value !== undefined) {
    if (t.type === "checkbox") {
      const sw = t.closest ? t.closest(".switch") : null;
      if (sw) {
        const lab = sw.querySelector(".switch-label");
        if (lab) lab.textContent = t.checked ? "开启" : "关闭";
      }
    }
    updateSettingsDirty();
    if (String(t.dataset.value || "").startsWith("log_")) updateLogPolicyUI();
  } else if (t.dataset.secret !== undefined) {
    updateSettingsDirty();
  } else if (t.dataset.proxyPlatform !== undefined) {
    updateSettingsDirty();
  } else if (t.dataset.proxyStreams !== undefined) {
    updateSettingsDirty();
  } else if (t.dataset.translatePlatform !== undefined) {
    updateSettingsDirty();
  }
}

function collectSettingsPayload() {
  const values = {};
  const translateOnEl = findValueInput("translate_enabled");
  const translateOn = !!(translateOnEl && translateOnEl.checked);
  for (let i = 0; i < VALUE_KEYS.length; i++) {
    const key = VALUE_KEYS[i];
    const meta = VALUE_META[key];
    const el = findValueInput(key);
    if (!el) return { error: "设置表单不完整，请刷新后重试" };
    if (meta.type === "bool") { values[key] = !!el.checked; continue; }
    if (meta.type === "text" || meta.type === "textarea") {
      const rawText = String(el.value == null ? "" : el.value).trim();
      if (translateOn && key === "translate_base_url" && !rawText) return { error: "开启标题翻译时请填写翻译服务地址（如 https://api.openai.com/v1）", focus: key };
      if (translateOn && key === "translate_model" && !rawText) return { error: "开启标题翻译时请填写翻译模型名称", focus: key };
      if (key === "translate_base_url" && rawText && !/^https?:\/\//i.test(rawText)) return { error: "翻译服务地址需以 http:// 或 https:// 开头", focus: key };
      if (meta.type === "textarea" && rawText) {
        let parsedTextarea = null;
        try { parsedTextarea = JSON.parse(rawText); } catch (e) { return { error: "「" + meta.label + "」必须是合法 JSON 对象", focus: key }; }
        if (!parsedTextarea || typeof parsedTextarea !== "object" || Array.isArray(parsedTextarea)) return { error: "「" + meta.label + "」必须是 JSON 对象（{...}）", focus: key };
      }
      values[key] = rawText;
      continue;
    }
    if (meta.type === "optional_number") {
      const rawOpt = String(el.value == null ? "" : el.value).trim();
      if (rawOpt === "") {
        values[key] = null;
      } else {
        const t = Number(rawOpt);
        if (!isFinite(t) || t < 0 || t > 2) return { error: "「" + meta.label + "」必须留空或填 0–2 之间的数字", focus: key };
        values[key] = t;
      }
      continue;
    }
    if (meta.type === "select") {
      const allowed = (Array.isArray(meta.options) ? meta.options : QUALITIES).map(o => o.value);
      if (allowed.indexOf(el.value) < 0) return { error: "「" + meta.label + "」取值无效", focus: key };
      values[key] = el.value;
      continue;
    }
    const raw = String(el.value).trim();
    if (raw === "") return { error: "请填写「" + meta.label + "」", focus: key };
    const n = Number(raw);
    if (!isFinite(n)) return { error: "「" + meta.label + "」必须是数字", focus: key };
    if (meta.type === "int" && !Number.isInteger(n)) return { error: "「" + meta.label + "」必须是整数", focus: key };
    values[key] = n;
  }
  values.platform_proxy_platforms = $$("#settingsForm [data-proxy-platform]:checked").map(el => el.dataset.proxyPlatform);
  values.platform_proxy_streams = !!($("#chkProxyStreams") && $("#chkProxyStreams").checked);
  values.translate_platforms = $$("#settingsForm [data-translate-platform]:checked").map(el => el.dataset.translatePlatform);
  const checks = [
    ["segment_minutes", values.segment_minutes === 0 || (values.segment_minutes >= 1 && values.segment_minutes <= 1440), "分段时长只能为 0（不分段）或 1–1440 之间的整数"],
    ["min_free_gb", values.min_free_gb >= 0 && values.min_free_gb <= 100000, "磁盘保护阈值需在 0–100000 GB 之间"],
    ["poll_interval_secs", values.poll_interval_secs >= 5 && values.poll_interval_secs <= 3600, "检测间隔需在 5–3600 秒之间"],
    ["detection_concurrency", values.detection_concurrency >= 1 && values.detection_concurrency <= 100, "检测并发限制需在 1–100 之间"],
    ["stall_timeout_secs", values.stall_timeout_secs >= 10 && values.stall_timeout_secs <= 600, "卡流超时需在 10–600 秒之间"],
    ["reconnect_base_secs", values.reconnect_base_secs >= 1 && values.reconnect_base_secs <= 60, "重连基础等待需在 1–60 秒之间"],
    ["reconnect_max_secs", values.reconnect_max_secs >= 1 && values.reconnect_max_secs <= 3600, "重连最大等待需在 1–3600 秒之间"],
    ["stop_grace_secs", values.stop_grace_secs >= 3 && values.stop_grace_secs <= 120, "FFmpeg 优雅停止等待需在 3–120 秒之间"],
    ["recording_check_secs", values.recording_check_secs >= 5 && values.recording_check_secs <= 600, "录制中检查间隔需在 5–600 秒之间"],
    ["cover_refresh_minutes", values.cover_refresh_minutes >= 1 && values.cover_refresh_minutes <= 1440, "封面刷新间隔需在 1–1440 分钟之间"],
    ["translate_max_tokens", values.translate_max_tokens === 0 || (values.translate_max_tokens >= 16 && values.translate_max_tokens <= 32768), "最大输出 Tokens 必须为 0（不发送）或 16–32768"],
  ];
  for (let i = 0; i < checks.length; i++) {
    if (!checks[i][1]) return { error: checks[i][2], focus: checks[i][0] };
  }
  if (values.reconnect_max_secs < values.reconnect_base_secs) {
    return { error: "重连最大等待不能小于重连基础等待", focus: "reconnect_max_secs" };
  }
  if (translateOn) {
    if (!values.translate_platforms.length) return { error: "开启标题翻译时至少选择一个需要翻译的平台", focus: "translate_model" };
    if (!(values.translate_timeout_secs >= 5 && values.translate_timeout_secs <= 300)) return { error: "开启标题翻译时超时需在 5–300 秒之间", focus: "translate_timeout_secs" };
  } else if (values.translate_timeout_secs !== 0 && !(values.translate_timeout_secs >= 5 && values.translate_timeout_secs <= 300)) {
    return { error: "翻译超时需为 0 或 5–300 秒", focus: "translate_timeout_secs" };
  }
  const secrets = {};
  for (let i = 0; i < SECRET_KEYS.length; i++) {
    const key = SECRET_KEYS[i];
    const el = findSecretInput(key);
    if (!el || el.disabled) continue;
    const raw = String(el.value == null ? "" : el.value);
    if (raw.trim() === "") continue;
    secrets[key] = key === "soop_password" ? raw : raw.trim();
  }
  const clear = Array.from(settingsState.clear);
  return { values: values, secrets: secrets, clear: clear };
}

function focusValue(key) {
  if (!key) return;
  const el = findValueInput(key);
  if (el) { try { el.focus(); if (typeof el.select === "function" && el.type !== "checkbox") el.select(); } catch (e) {} }
}

async function saveSettings() {
  if (settingsState.saving) return;
  updateSettingsDirty();
  if (!settingsState.loaded || !settingsState.data) {
    toast("设置尚未加载完成，请稍后重试", true);
    return;
  }
  if (!settingsState.dirty) {
    toast("没有需要保存的修改");
    return;
  }
  const payload = collectSettingsPayload();
  if (payload.error) {
    toast(payload.error, true);
    focusValue(payload.focus);
    return;
  }
  if (payload.clear.length > 0) {
    const labels = payload.clear.map(k => (SECRET_META[k] ? SECRET_META[k].label : k));
    if (!confirm("确定清除以下已保存的配置吗？\n" + labels.join("、") + "\n\n保存后立即生效，需要重新填写才能恢复。")) return;
  }
  settingsState.saving = true;
  updateSettingsDirty();
  hideSettingsError();
  let saved = false;
  let updated = null;
  try {
    updated = await api("PUT", "api/settings", { values: payload.values, secrets: payload.secrets, clear: payload.clear });
    saved = true;
    state.proxyTestResult = null;
    state.proxyTestError = "";
    state.translateTestResult = null;
    state.translateTestError = "";
    const originalValues = (settingsState.data && settingsState.data.values) || {};
    const changedValueCount = Object.keys(payload.values || {}).filter(k => JSON.stringify(payload.values[k]) !== JSON.stringify(originalValues[k])).length;
    const changedCount = changedValueCount + Object.keys(payload.secrets || {}).length + (payload.clear || []).length;
    toast("设置已保存并即时生效" + (changedCount > 0 ? "（本次更新 " + changedCount + " 项设置）" : ""), false,
      { title: "设置已保存", source: "设置", key: "settings-save", kind: "settings.saved" });
  } catch (e) {
    const msg = (e && e.message) ? e.message : "保存失败";
    showSettingsError("保存失败：" + msg);
    toast(msg, true);
  } finally {
    settingsState.saving = false;
    if (saved) {
      settingsState.dirty = false;
      settingsState.clear = new Set();
      if (updated && updated.values) applySettingsData(updated);
      const ok = await loadSettings({ toastError: false, silentError: true });
      if (!ok && updated && updated.values) applySettingsData(updated);
    } else {
      updateSettingsDirty();
    }
  }
}

async function loadSystemInfo() {
  const seq = ++systemSeq;
  try {
    const sys = await api("GET", "api/system");
    if (seq !== systemSeq) return;
    if (sys && typeof sys === "object") { state.system = sys; applySystemInfo(); }
  } catch (e) {
    if (seq === systemSeq) applySystemInfo();
  }
}

function applySystemInfo() {
  const sys = state.system || {};
  const h = state.health || {};
  const eng = h.engine || {};
  /* 健康检查每 3 秒刷新，优先于设置页打开时缓存的 /api/system 快照 */
  const ff = eng.ffmpeg || sys.ffmpeg || {};
  const recDir = String(sys.recordings_dir || eng.recordings_dir || "");
  const storage = state.storage || {};
  const recShow = String(storage.recording_dir_display || recDir || "");
  const dataDir = String(sys.data_dir || eng.data_dir || "");
  const version = String(sys.version || h.version || "");
  const osName = sys.os ? String(sys.os) : "";
  const arch = sys.arch ? String(sys.arch) : "";
  const setText = (id, text, cls) => {
    const el = document.getElementById(id);
    if (!el) return;
    el.textContent = text;
    if (cls !== undefined) el.className = cls;
  };
  setText("dirRecordings", recShow || "—", "readonly-val path-val");
  const dirRecEl = document.getElementById("dirRecordings");
  if (dirRecEl) dirRecEl.title = recDir || "";
  setText("dirData", dataDir || "—", "readonly-val path-val");
  setText("aboutAppName", "直播录传", "readonly-val");
  setText("aboutVersion", version ? "v" + version : "—", "readonly-val");
  setText("aboutRuntime", (osName || arch) ? [osName, arch].filter(Boolean).join(" / ") : "—", "readonly-val");
  const avail = ff.available === true;
  setText("aboutFfmpegVersion", avail ? (ff.version ? String(ff.version) : "可用") : "未找到可用的 FFmpeg", "readonly-val" + (avail ? " ok" : " bad"));
  setText("aboutFfmpegPath", ff.path ? String(ff.path) : "—", "readonly-val path-val");
  setText("aboutFfprobe", avail ? (ff.ffprobe_available ? "可用" : "不可用") : "不可用", "readonly-val" + (avail && ff.ffprobe_available ? " ok" : " bad"));
  setText("aboutRecordingsDir", recShow || "—", "readonly-val path-val");
  const aboutRecEl = document.getElementById("aboutRecordingsDir");
  if (aboutRecEl) aboutRecEl.title = recDir || "";
  setText("aboutDataDir", dataDir || "—", "readonly-val path-val");
  const disk = h.disk || sys.disk || null;
  let diskText = "—";
  let diskCls = "readonly-val";
  if (disk) {
    diskText = "可用 " + fmtSize(disk.free_bytes) + " / 总量 " + fmtSize(disk.total_bytes) +
      (disk.percent_free != null ? " · 空闲 " + fmtPercent(disk.percent_free) : "");
    if (disk.low) diskCls += " bad";
  }
  setText("aboutDisk", diskText, diskCls);
  const av = $("#appVersion");
  if (av && !av.textContent && version) av.textContent = "v" + version;
}

/* ------------------------------ 视频 ------------------------------ */

function contentUrl(path, download, root) {
  let url = "api/content?path=" + encodeURIComponent(path) + (download ? "&download=1" : "");
  if (root) url += "&root=" + encodeURIComponent(root);
  return url;
}

function renderCrumbs(path) {
  const crumb = $("#crumb");
  if (!crumb) return;
  const segs = String(path || "").split("/").filter(s => s !== "");
  let acc = "";
  let html = '<button type="button" data-crumb="" title="录像库根目录">录像库</button>';
  segs.forEach((seg, i) => {
    acc += (i ? "/" : "") + seg;
    html += '<span class="sep">/</span><button type="button" data-crumb="' + esc(acc) + '" title="' + esc(acc) + '">' + esc(seg) + "</button>";
  });
  setHtml(crumb, html);
}

function renderFiles(data) {
  const all = Array.isArray(data.entries) ? data.entries : [];
  const list = all.filter(e => e && typeof e.path === "string");
  const path = String(data.path || "");
  state.filesPath = path;
  state.filesData = data;
  state.filesRoot = String(data.root || "");
  state.filesError = "";
  const errEl = $("#fileError");
  if (errEl) { errEl.style.display = "none"; setHtml(errEl, ""); }
  renderCrumbs(path);

  const table = $("#fileTable");
  if (table) {
    let rows = "";
    if (path !== "" && data.parent !== null && data.parent !== undefined) {
      rows += '<tr class="file-up"><td colspan="4"><a href="#" data-dir="' + esc(String(data.parent)) + '" title="返回上一级目录">↑ 上一级</a></td></tr>';
    }
    list.forEach(e => {
      const isDir = !!e.is_dir;
      const name = String(e.name || e.path.split("/").pop() || "");
      const ext = entryExt(e);
      const playable = e.playable === true;
      const canTry = !isDir && (ext === "mp4" || ext === "ts" || ext === "flv" || ext === "mkv" || ext === "webm" || ext === "mov" || ext === "m4v" || playable);
      const ico = isDir ? "📁" : (canTry ? "🎬" : "📄");
      let nameHtml;
      if (isDir) {
        nameHtml = '<a href="#" data-dir="' + esc(e.path) + '" title="' + esc(name) + '（点击打开文件夹）">' + esc(name) + "</a>";
      } else if (canTry) {
        nameHtml = '<a href="#" data-play="' + esc(e.path) + '" title="' + esc(name) + '（点击播放）">' + esc(name) + "</a>";
      } else {
        nameHtml = '<span class="file-name" title="' + esc(name) + '">' + esc(name) + "</span>";
      }
      let actions = "";
      if (isDir) {
        actions = '<button class="btn sm ghost" type="button" data-dir="' + esc(e.path) + '" title="打开文件夹">打开</button>';
      } else {
        if (canTry) {
          actions += '<button class="btn sm ghost" type="button" data-play="' + esc(e.path) + '" title="' +
            (ext === "mp4" ? "在浏览器中播放" : "尝试在浏览器中播放（浏览器可能不支持此格式）") + '">' + (ext === "mp4" ? "播放" : "尝试播放") + "</button>";
        }
      actions += '<a class="btn sm ghost" href="' + esc(contentUrl(e.path, true, state.filesRoot)) + '" download="' + esc(name) + '" title="下载到本机">下载</a>';
      }
      rows += "<tr>" +
        '<td><span class="file-ico" aria-hidden="true">' + ico + "</span>" + nameHtml + "</td>" +
        "<td>" + (isDir ? "—" : esc(fmtSize(e.size))) + "</td>" +
        "<td>" + esc(fmtTime(e.modified)) + "</td>" +
        '<td><div class="row-actions">' + actions + "</div></td>" +
      "</tr>";
    });
    setHtml(table, rows);
  }

  const empty = $("#fileEmpty");
  if (empty) {
    empty.textContent = path ? "该目录下还没有文件" : "录像库还是空的，录制完成后文件会出现在这里";
    empty.style.display = list.length ? "none" : "block";
  }
  const dirs = list.filter(e => e.is_dir).length;
  const files = list.length - dirs;
  const fileBytes = list.reduce((sum, e) => sum + (!e.is_dir && isFinite(Number(e.size)) ? Number(e.size) : 0), 0);
  const meta = $("#filesMeta");
  if (meta) {
    meta.textContent = list.length
      ? "共 " + list.length + " 项" + (dirs ? " · " + dirs + " 个文件夹" : "") + (files ? " · " + files + " 个文件 · 合计 " + fmtSize(fileBytes) : "")
      : "";
  }
  const disp = $("#filesDisplayPath");
  if (disp) {
    const shown = data.display_path ? String(data.display_path) : "";
    disp.textContent = shown ? "实际路径：" + shown : "";
    disp.title = shown;
  }
}

function renderFilesError(message, requestedPath) {
  state.filesData = null;
  state.filesError = message;
  state.filesPath = requestedPath || "";
  const table = $("#fileTable");
  if (table) setHtml(table, "");
  const empty = $("#fileEmpty");
  if (empty) empty.style.display = "none";
  const meta = $("#filesMeta");
  if (meta) meta.textContent = "";
  const disp = $("#filesDisplayPath");
  if (disp) { disp.textContent = ""; disp.title = ""; }
  renderCrumbs(requestedPath || "");
  const errEl = $("#fileError");
  if (errEl) {
    errEl.style.display = "block";
    setHtml(errEl,
      '<div class="file-error-title">无法打开该目录</div>' +
      "<div>" + esc(message) + "</div>" +
      '<div class="toolbar"><button class="btn sm" type="button" data-files-retry="1">重试</button>' +
      '<button class="btn sm ghost" type="button" data-files-root="1">返回录像库根目录</button></div>');
  }
}

async function loadFiles(path, opts) {
  opts = opts || {};
  const target = typeof path === "string" ? path : "";
  const root = opts.root !== undefined && opts.root !== null ? String(opts.root) : (state.filesRoot || "");
  const seq = ++filesSeq;
  const meta = $("#filesMeta");
  if (meta) meta.textContent = "加载中…";
  try {
    const params = [];
    if (target) params.push("path=" + encodeURIComponent(target));
    if (root) params.push("root=" + encodeURIComponent(root));
    const data = await api("GET", "api/videos" + (params.length ? "?" + params.join("&") : ""));
    if (seq !== filesSeq) return;
    if (!data || typeof data !== "object") throw new Error("录像库返回格式异常");
    renderFiles(data);
  } catch (e) {
    if (seq !== filesSeq) return;
    const msg = (e && e.message) ? e.message : "请求失败";
    renderFilesError(msg, target);
    if (opts.toastError) toast("读取录像库失败：" + msg, true);
  }
}

function findFileEntry(path) {
  const entries = (state.filesData && Array.isArray(state.filesData.entries)) ? state.filesData.entries : [];
  return entries.find(e => e && e.path === path) || null;
}

function openPlayer(entry, root) {
  if (!entry || typeof entry.path !== "string" || !entry.path) return;
  const modal = $("#playerModal"), video = $("#playerVideo"), warn = $("#playerWarn");
  if (!modal || !video) return;
  const dialog = modal.querySelector(".modal");
  if (dialog && !modal._lrFloatReady) {
    const dirs = ["n", "e", "s", "w", "ne", "nw", "se", "sw"];
    dialog.insertAdjacentHTML("beforeend", dirs.map(d => '<div class="lr-win-resize ' + d + '" data-dir="' + d + '" aria-hidden="true"></div>').join(""));
    initFloatingWindow(dialog, {
      storageKey: "lr-video-window-v1", minWidth: 480, minHeight: 340, defaultWidth: 1120, defaultHeight: 760,
      headSelector: ".modal-head", maxBtnSelector: "#playerMax", resetBtnSelector: "#playerReset",
    });
    modal._lrFloatReady = true;
  }
  const name = String(entry.name || entry.path.split("/").pop() || "视频");
  const playRoot = root !== undefined && root !== null ? String(root) : (state.filesRoot || "");
  state.playerRoot = playRoot;
  const ext = entryExt(entry);
  const isMp4 = ext === "mp4";
  state.playerEntry = entry;
  const title = $("#playerTitle");
  if (title) title.textContent = "视频播放";
  const nameEl = $("#playerName");
  if (nameEl) { nameEl.textContent = name; nameEl.title = name; }
  const dl = $("#playerDownload");
  if (dl) { dl.href = contentUrl(entry.path, true, playRoot); dl.setAttribute("download", name); }
  if (warn) {
    warn.classList.remove("bad");
    if (isMp4) { warn.hidden = true; warn.textContent = ""; }
    else {
      warn.hidden = false;
      warn.textContent = ext === "ts"
        ? "浏览器可能无法直接播放 TS 文件。如无法播放，请点击下方「下载文件」，使用本地播放器打开。"
        : "浏览器可能不支持此格式的直接播放。如无法播放，请下载后使用本地播放器打开。";
    }
  }
  state.lastFocus = document.activeElement;
  modal.hidden = false;
  document.body.classList.add("modal-open");
  /* 仅播放 /api/videos 返回的 entries[].path，经 encodeURIComponent 拼到 api/content */
  video.src = contentUrl(entry.path, false, playRoot);
  try {
    const p = video.play();
    if (p && typeof p.catch === "function") p.catch(() => {});
  } catch (e) {}
  const closeBtn = $("#playerClose");
  if (closeBtn) { try { closeBtn.focus(); } catch (e) {} }
}

function closePlayer() {
  const modal = $("#playerModal"), video = $("#playerVideo");
  const wasOpen = !!(modal && !modal.hidden);
  if (modal && !modal.hidden) modal.hidden = true;
  document.body.classList.remove("modal-open");
  if (video) {
    try { video.pause(); } catch (e) {}
    if (video.getAttribute("src")) {
      video.removeAttribute("src");
      try { video.load(); } catch (e) {}
    }
  }
  const warn = $("#playerWarn");
  if (warn) { warn.hidden = true; warn.textContent = ""; warn.classList.remove("bad"); }
  state.playerEntry = null;
  state.playerRoot = "";
  if (wasOpen && state.lastFocus && typeof state.lastFocus.focus === "function" && document.contains(state.lastFocus)) {
    try { state.lastFocus.focus(); } catch (e) {}
  }
  state.lastFocus = null;
}

/* ------------------------------ 日志（独立模块 logs.js） ------------------------------ */

const logPage = createLogPage({ state, $, $$, esc, api, toast, fmtDur, setHtml, roomName });
const selfCheckUi = createSelfCheckUi({ $, esc, api, toast, fmtTime, fmtSize, openLrModal, hostById });
const ensureLogPanes = (...args) => logPage.ensureLogPanes(...args);
const syncLogSelect = (...args) => logPage.syncLogSelect(...args);
const loadLogs = (...args) => logPage.loadLogs(...args);
const updateLogAutoHint = (...args) => logPage.updateLogAutoHint(...args);

/* ------------------------------ 事件绑定 ------------------------------ */

$$(".tab").forEach(b => b.addEventListener("click", () => switchView(b.dataset.view)));

$("#btnRefresh").addEventListener("click", async function () {
  const btn = this;
  if (btn.disabled) return;
  btn.disabled = true;
  const old = btn.textContent;
  btn.textContent = "刷新中…";
  try { await refreshCurrent({ manual: true }); }
  finally { if (btn.isConnected) { btn.disabled = false; btn.textContent = old; } }
});

async function engineAction(action) {
  if (state.engineBusy) return;
  const eng = (state.health && state.health.engine) || {};
  const activeRecs = (state.health && Array.isArray(state.health.recording)) ? state.health.recording.length : 0;
  if (action === "stop" || action === "restart") {
    const lead = action === "stop"
      ? "停止引擎会优雅停止所有正在进行的录制任务（" + activeRecs + " 个），并停止自动检测与录制。"
      : "重启引擎会先优雅停止所有正在进行的录制任务（" + activeRecs + " 个）并等待收尾，然后重新启动引擎。";
    if (!confirm(lead + "\n\n确定继续吗？")) return;
  }
  state.engineBusy = true;
  state.engineAction = action;
  updateEngineButton(eng);
  try {
    const r = await api("POST", "api/engine", { action: action }, { timeoutMs: 130000 });
    const engineTitle = action === "start" ? "录制引擎已启动" : action === "stop" ? "录制引擎已停止" : "录制引擎已重启";
    const engineText = (r && r.message) ? String(r.message) : (action === "start" ? "录制值守已启动，正在重新检测直播间" : action === "stop" ? "录制值守已停止，自动检测与自动录制已停止" : "录制值守已重启，正在重新检测直播间");
    toast(engineText, false, { title: engineTitle, source: "录制引擎", key: "engine:" + action + ":" + Date.now(), timeout: 4500, kind: "recorder.engine_action" });
  } catch (e) {
    toast(e && e.message ? e.message : "引擎操作失败", true);
  } finally {
    state.engineBusy = false;
    state.engineAction = "";
    try { await loadHealth(); } catch (e) { updateEngineButton((state.health && state.health.engine) || eng); }
    try { await loadRooms(false); } catch (e) {}
  }
}
const engineStartBtn = $("#btnEngineStart");
if (engineStartBtn) engineStartBtn.addEventListener("click", () => engineAction("start"));
const engineRestartBtn = $("#btnEngineRestart");
if (engineRestartBtn) engineRestartBtn.addEventListener("click", () => engineAction("restart"));
const engineStopBtn = $("#btnEngineStop");
if (engineStopBtn) engineStopBtn.addEventListener("click", () => engineAction("stop"));

/* 概览：历史录制的播放 / 打开目录 / 删除 */
$("#historyList").addEventListener("click", onHistoryClick);

/* 直播间：添加栏 */
$("#btnAddRoom").addEventListener("click", addRooms);
const btnOpenAddRoom = $("#btnOpenAddRoom");
if (btnOpenAddRoom) btnOpenAddRoom.addEventListener("click", openAddRoomModal);
const btnCloseAddRoom = $("#btnCloseAddRoom");
if (btnCloseAddRoom) btnCloseAddRoom.addEventListener("click", closeAddRoomModal);
const btnDoneAddRoom = $("#btnDoneAddRoom");
if (btnDoneAddRoom) btnDoneAddRoom.addEventListener("click", closeAddRoomModal);
const addRoomModal = $("#addRoomModal");
if (addRoomModal) addRoomModal.addEventListener("click", e => { if (e.target === addRoomModal) closeAddRoomModal(); });
$("#newUrl").addEventListener("keydown", e => {
  if (e.key === "Enter" && !e.shiftKey && !e.altKey && !e.isComposing) { e.preventDefault(); addRooms(); }
});
$$(".chip[data-fill]").forEach(c => c.addEventListener("click", () => {
  const ta = $("#newUrl");
  if (!ta) return;
  ta.value = c.dataset.fill || "";
  try { ta.focus(); ta.setSelectionRange(ta.value.length, ta.value.length); } catch (e) {}
}));
$("#addResult").addEventListener("click", e => {
  const btn = e.target && e.target.closest ? e.target.closest("[data-dismiss-add]") : null;
  if (btn) showAddResult([], []);
});
$("#roomFilter").addEventListener("change", e => { state.roomFilter = e.target.value || ""; renderRooms(true); });
$("#roomPlatform").addEventListener("change", e => { state.roomPlatform = e.target.value || ""; renderRooms(true); });

/* 直播间：卡片操作（事件委托，卡片重绘后无需重新绑定） */
$("#roomGrid").addEventListener("click", e => {
  const btn = e.target && e.target.closest ? e.target.closest("button[data-act]") : null;
  if (!btn || btn.disabled || !$("#roomGrid").contains(btn)) return;
  const card = btn.closest(".room-card");
  if (!card) return;
  const room = findRoom(card.dataset.roomId);
  if (!room) return;
  const act = btn.dataset.act;
  if (act === "check") roomAction(room, act);
  else if (act === "delete") deleteRoom(room);
});
$("#roomGrid").addEventListener("change", e => {
  const t = e.target;
  if (!t || !t.dataset) return;
  const card = t.closest ? t.closest(".room-card") : null;
  if (!card) return;
  const room = findRoom(card.dataset.roomId);
  if (!room) return;
  if (t.classList.contains("roomQuality")) changeRoomQuality(t, room);
  else if (t.classList.contains("roomEnabled")) changeRoomEnabled(t, room);
});
$("#roomGrid").addEventListener("focusout", () => {
  setTimeout(() => {
    const grid = $("#roomGrid");
    if (grid && state.roomsPending && !grid.contains(document.activeElement)) renderRooms(true);
  }, 0);
});

/* 设置页 */
$$("#settingsNav button").forEach(btn => btn.addEventListener("click", () => {
  const g = btn.dataset.group;
  if (!g) return;
  settingsState.group = g;
  applySettingsGroup();
}));
$("#btnSaveSettings").addEventListener("click", saveSettings);
$("#settingsForm").addEventListener("input", onSettingsInput);
$("#settingsForm").addEventListener("change", e => {
  const t = e.target;
  if (!t || !t.dataset) return;
  if (t.dataset.clear !== undefined) { onClearToggle(t); return; }
  onSettingsInput(e);
});
$("#settingsForm").addEventListener("click", e => {
  const t = e.target;
  if (!t || !t.closest) return;
  const subBtn = t.closest("#coverTitleSubnav [data-subgroup]");
  if (subBtn) {
    settingsState.subgroup = subBtn.dataset.subgroup || "cover";
    applySettingsGroup();
    return;
  }
  const retry = t.closest("[data-settings-retry]");
  if (retry) { loadSettings({ toastError: true }); return; }
  if (t.closest("[data-refresh-app-log]")) { loadAppLogStats(); return; }
  if (t.closest("[data-pick-recording-dir]")) { pickRecordingDirectory(); return; }
  if (t.closest("[data-reset-recording-dir]")) { resetRecordingDirectory(); return; }
  if (t.closest("[data-refresh-storage]")) { loadStorage({ toastError: true }); return; }
  if (t.closest("[data-restart-onboarding]")) { restartOnboardingFromAbout(); return; }
  if (t.closest("[data-test-proxy]")) { testProxy(); return; }
  if (t.closest("[data-clear-covers]")) { clearCoverCache(); return; }
  if (t.closest("[data-test-translate]")) { testTranslate(); return; }
  const toggle = t.closest("[data-toggle-secret]");
  if (toggle) {
    const key = toggle.dataset.toggleSecret;
    const input = findSecretInput(key);
    if (!input) return;
    const masked = input.classList.toggle("masked-input");
    toggle.textContent = masked ? "显示" : "隐藏";
    toggle.setAttribute("aria-pressed", masked ? "false" : "true");
  }
});

/* 视频页 */
$("#btnFilesRefresh").addEventListener("click", async function () {
  if (this.disabled) return;
  this.disabled = true;
  const old = this.textContent;
  this.textContent = "刷新中…";
  try { await loadFiles(state.filesPath, { toastError: true }); }
  finally { if (this.isConnected) { this.disabled = false; this.textContent = old; } }
});
$("#fileTable").addEventListener("click", e => {
  const t = e.target;
  if (!t || !t.closest) return;
  const dirEl = t.closest("[data-dir]");
  if (dirEl && $("#fileTable").contains(dirEl)) {
    e.preventDefault();
    loadFiles(String(dirEl.dataset.dir == null ? "" : dirEl.dataset.dir), { toastError: true });
    return;
  }
  const playEl = t.closest("[data-play]");
  if (playEl && $("#fileTable").contains(playEl)) {
    e.preventDefault();
    const entry = findFileEntry(playEl.dataset.play);
    if (entry) openPlayer(entry);
    else toast("文件已不在当前目录，请刷新后重试", true);
  }
});
$("#crumb").addEventListener("click", e => {
  const btn = e.target && e.target.closest ? e.target.closest("[data-crumb]") : null;
  if (!btn) return;
  loadFiles(btn.dataset.crumb || "", { toastError: true });
});
$("#fileError").addEventListener("click", e => {
  const t = e.target;
  if (!t || !t.closest) return;
  if (t.closest("[data-files-retry]")) { loadFiles(state.filesPath || "", { toastError: true }); return; }
  if (t.closest("[data-files-root]")) { loadFiles("", { toastError: true }); }
});

/* 视频播放弹窗 */
$("#playerClose").addEventListener("click", closePlayer);
$("#playerModal").addEventListener("click", e => {
  if (e.target === $("#playerModal")) closePlayer();
});
$("#playerVideo").addEventListener("error", () => {
  const modal = $("#playerModal");
  if (!modal || modal.hidden || !state.playerEntry) return;
  const warn = $("#playerWarn");
  if (!warn) return;
  warn.hidden = false;
  warn.classList.add("bad");
  warn.textContent = "无法播放此文件：浏览器可能不支持该格式，或文件尚未完成收尾。请点击下方「下载文件」，使用本地播放器打开。";
});
document.addEventListener("keydown", e => {
  if (e.key === "Escape") {
    const modal = $("#playerModal");
    if (modal && !modal.hidden) closePlayer();
    const addRoom = $("#addRoomModal");
    if (addRoom && !addRoom.hidden) closeAddRoomModal();
  }
  if (e.key === "Tab") {
    const modal = $("#lrModalRoot .lr-modal");
    if (!modal) return;
    const focusables = $$('button:not([disabled]),[href],input:not([disabled]),select:not([disabled]),textarea:not([disabled]),[tabindex]:not([tabindex="-1"])', modal)
      .filter(el => el.offsetParent !== null);
    if (!focusables.length) {
      e.preventDefault();
      try { modal.focus(); } catch (_) {}
      return;
    }
    const first = focusables[0], last = focusables[focusables.length - 1];
    if (e.shiftKey && (document.activeElement === first || !modal.contains(document.activeElement))) {
      e.preventDefault();
      try { last.focus(); } catch (_) {}
    } else if (!e.shiftKey && (document.activeElement === last || !modal.contains(document.activeElement))) {
      e.preventDefault();
      try { first.focus(); } catch (_) {}
    }
  }
});

/* 日志页事件绑定 */
logPage.initLogEvents();

/* 窗口 / 页面生命周期 */
window.addEventListener("resize", syncSticky);
window.addEventListener("beforeunload", e => {
  if (state.view === "settings" && settingsState.dirty) {
    e.preventDefault();
    e.returnValue = "";
    return "";
  }
});
document.addEventListener("visibilitychange", () => {
  if (state.view === "logs") { logPage.onVisibilityChange(); return; }
  if (document.hidden) return;
  if (state.view === "home" || state.view === "rooms") {
    loadHealth().catch(() => {});
    if (state.view === "rooms") loadRooms().catch(() => {});
  } else if (state.view === "remote") loadRemoteHosts().catch(() => {});
});

/* ------------------------------ 远程主机管理 ------------------------------ */

const remoteHostsView = createRemoteHostsView({
  state, esc, fmtTime, fmtSize, fmtClock, fmtDur, fmtPercent, platformLabel, isRemoteWarningDismissed,
});
const remoteHostCardHtml = (...args) => remoteHostsView.remoteHostCardHtml(...args);
const fmtBps = (...args) => remoteHostsView.fmtBps(...args);

function isRemoteWarningDismissed(key) {
  return state.dismissedRemoteWarnings[key] === true;
}

const REMOTE_WARNING_STORE = "lr-remote-dismissed-warnings-v1";
const REMOTE_WARNING_STORE_MAX = 100;

function loadRemoteWarningDismissals() {
  try {
    const raw = localStorage.getItem(REMOTE_WARNING_STORE);
    if (!raw) return {};
    const parsed = JSON.parse(raw);
    if (!parsed || typeof parsed !== "object" || Array.isArray(parsed)) return {};
    const out = {};
    Object.keys(parsed).slice(-REMOTE_WARNING_STORE_MAX).forEach(k => {
      if (typeof k === "string" && k.length > 0 && k.length <= 400 && parsed[k] === true) out[k] = true;
    });
    return out;
  } catch (_) {
    return {};
  }
}

function saveRemoteWarningDismissals() {
  try {
    const keys = Object.keys(state.dismissedRemoteWarnings || {}).filter(k => state.dismissedRemoteWarnings[k] === true);
    const keep = keys.slice(-REMOTE_WARNING_STORE_MAX);
    const out = {};
    keep.forEach(k => { out[k] = true; });
    state.dismissedRemoteWarnings = out;
    localStorage.setItem(REMOTE_WARNING_STORE, JSON.stringify(out));
  } catch (_) {
    // localStorage unavailable: keep in-memory dismissals for this page session.
  }
}

function dismissRemoteWarning(btn) {
  const kind = btn && btn.dataset ? btn.dataset.dismissRemoteWarning : "";
  const key = btn && btn.dataset ? (btn.dataset.warningKey || "") : "";
  if (key) state.dismissedRemoteWarnings[key] = true;
  else if (kind === "old-files" && btn.dataset.hostId) state.dismissedRemoteWarnings["old-files:" + btn.dataset.hostId] = true;
  saveRemoteWarningDismissals();
  if (state.view === "remote") renderRemoteHosts();
}

function renderRemoteOnboarding() {
  const box = $("#remoteOnboarding");
  if (!box) return;
  const checked = state.remoteOnboardingChecked === true;
  const busy = state.remoteOnboardingBusy === true;
  box.innerHTML =
    '<div class="card remote-onboarding-card">' +
      '<div class="remote-onboarding-badge">远程录制功能</div>' +
      '<h2 class="remote-onboarding-title">启用远程主机前请阅读并确认</h2>' +
      '<p class="remote-onboarding-lead">远程主机功能通过 Hysteria 2 隧道把直播录制任务分发到你自己的 Linux 远程主机。远程 Agent 负责直连平台录制并按设定时长生成 TS 分段；本机负责独立拉回、校验、合并 MP4。请确认你了解它的功能、权限要求和风险后再开启。</p>' +
      '<div class="remote-onboarding-grid">' +
        '<div class="remote-onboarding-section"><h3>功能说明</h3><ul>' +
          '<li>本地 App 继续负责平台直播解析、开播检测、调度和录像归档。</li>' +
          '<li>远程主机运行 Agent、Hysteria 2 和 FFmpeg，Agent 直接录制直播流并按设定时长生成 TS 分段；安装时通过 GitHub Release 获取安装脚本与 Agent，并由 Agent 下载组件缓存。</li>' +
          '<li>App 通过 Hysteria 2 隧道（TLS、Salamander 混淆、UDP 端口跳跃、Brutal 拥塞控制）向 Agent 下发任务并拉取分段。</li>' +
          '<li>拉取/校验与本地合并相互独立：损坏分段会重拉，校验通过后通知远程删除；本机按累计时长整段无损合并 MP4。</li>' +
          '<li>多台远程主机按正在录制占比自动均衡；远程离线、满额或磁盘不足时由本机录制兜底。</li>' +
        '</ul></div>' +
        '<div class="remote-onboarding-section"><h3>需要的权限与条件</h3><ul>' +
          '<li>远程主机需为 Linux x86_64、systemd，安装脚本需 root 权限执行。</li>' +
          '<li>运行时文件全部安装到 <code>/opt/liverecsync</code>，并注册 systemd 服务、写入防火墙端口重定向规则。</li>' +
          '<li>若使用云厂商，需要放行 Hysteria 监听 UDP 端口及端口跳跃 UDP 范围（默认 UDP 24443、30000–30100）；临时现场配对使用 HTTPS（TCP 17891），配对完成后可关闭。</li>' +
          '<li>需要远程主机能够直连直播平台 CDN；远程录制不提供拉流代理。</li>' +
          '<li>App 会生成每台主机独立的 CA 证书、Agent Token、Hysteria 认证密码和 Salamander 密码，敏感信息加密保存在本机应用数据目录。</li>' +
        '</ul></div>' +
        '<div class="remote-onboarding-section remote-onboarding-risk"><h3>风险提示</h3><ul>' +
          '<li>远程主机会持续消耗 CPU、内存、磁盘、上行带宽和公网流量，请使用你信任且可管理的服务器。</li>' +
          '<li>安装脚本会在远端生成配置与密钥；请通过可信网络安装，不要公开分享远程控制凭据、TLS 私钥、Agent Token 或配对码。</li>' +
          '<li>本地校验成功并通知 Agent 删除源文件前，远程主机磁盘会暂存 TS 分段；远程最低剩余空间默认 5 GB，请按实际码率调整。</li>' +
          '<li>删除远程主机配置不会自动卸载远端程序或清理远端文件；强制删除会放弃未拉回分段并可能丢失该部分录像。</li>' +
          '<li>关闭或停用远程功能前，请确认没有正在进行的远程录制任务；应用会在停止前提示，并阻止存在活动任务时直接关闭。</li>' +
        '</ul></div>' +
      '</div>' +
      '<label class="remote-onboarding-agree"><input type="checkbox" id="remoteOnboardingCheck"' + (checked ? " checked" : "") + (busy ? " disabled" : "") + '><span>我已阅读并理解上述功能、权限要求和风险，确认启用远程主机</span></label>' +
      '<div class="remote-onboarding-actions"><button class="btn" type="button" id="btnEnableRemoteFeature"' + (!checked || busy ? " disabled" : "") + '>' + (busy ? "正在启用…" : "启用远程主机") + "</button></div>" +
    "</div>";
  const check = $("#remoteOnboardingCheck");
  if (check) check.addEventListener("change", () => {
    state.remoteOnboardingChecked = !!check.checked;
    renderRemoteOnboarding();
  });
  const btn = $("#btnEnableRemoteFeature");
  if (btn) btn.addEventListener("click", async () => {
    if (!state.remoteOnboardingChecked || state.remoteOnboardingBusy) return;
    state.remoteOnboardingBusy = true;
    renderRemoteOnboarding();
    try {
      await api("POST", "api/remote-feature", { enabled: true, confirmed: true }, { timeoutMs: 15000 });
      state.remoteFeatureEnabled = true;
      toast("远程主机功能已启用");
      await loadRemoteHosts();
    } catch (e) {
      toast((e && e.message) || "启用远程主机失败", true);
    } finally {
      state.remoteOnboardingBusy = false;
      renderRemoteHosts();
    }
  });
}

function renderLocalHysteria() {
  const box = $("#remoteLocalHysteriaSlot");
  if (!box) return;
  const h = state.localHysteria || {};
  const current = String(h.current || "");
  const latest = String(h.latest || "");
  const normVer = s => {
    const m = String(s || "").match(/\d+(?:\.\d+){0,2}/);
    if (!m) return "";
    const parts = m[0].split(".");
    while (parts.length > 1 && parts[parts.length - 1] === "0") parts.pop();
    return parts.map(x => String(Number(x))).join(".");
  };
  const compareVer = (a, b) => {
    const aa = normVer(a).split(".").filter(Boolean).map(Number);
    const bb = normVer(b).split(".").filter(Boolean).map(Number);
    for (let i = 0; i < Math.max(aa.length, bb.length); i++) {
      const x = aa[i] || 0, y = bb[i] || 0;
      if (x !== y) return x < y ? -1 : 1;
    }
    return 0;
  };
  const outdated = current && latest ? compareVer(current, latest) < 0 : h.outdated === true;
  const stateText = String(h.state || "idle");
  const busy = state.localHysteriaBusy || stateText === "downloading" || stateText === "restarting";
  const label = !current ? "未安装" : (outdated ? current + " → " + latest : current + " 已是最新");
  const tagClass = !current ? "warn" : (outdated ? "warn" : "ok");
  const msg = h.message ? '<div class="muted local-hysteria-msg">' + esc(String(h.message)) + "</div>" : "";
  const showUpdate = !busy && current && outdated;
  const showLatest = !busy && current && !outdated;
  const actionHtml =
    (showUpdate
      ? '<button class="btn sm" type="button" id="btnUpdateLocalHysteria">更新 Hysteria</button>'
      : (showLatest
        ? '<button class="btn sm ghost" type="button" id="btnLocalHysteriaLatest" disabled>已是最新</button>'
        : '<button class="btn sm" type="button" id="btnUpdateLocalHysteria" disabled>' + (busy ? "更新中…" : (current ? "更新 Hysteria" : "安装 Hysteria")) + "</button>")) +
    '<button class="btn sm ghost" type="button" id="btnResetLocalHysteria"' + (busy || state.localHysteriaResetBusy ? " disabled" : "") + ">" + (state.localHysteriaResetBusy ? "重置中…" : "重置") + "</button>";
  const html = '<div class="local-hysteria-main"><h3 style="margin:0 0 4px">本机 Hysteria 客户端</h3>' +
    '<div class="local-hysteria-version"><span class="remote-version-badge ' + tagClass + '">' + esc(label) + "</span>" +
    '<span class="muted">官方稳定版：' + esc(latest || "检查中…") + "</span></div>" + msg + "</div>" +
    '<div class="local-hysteria-actions">' + actionHtml + "</div>";
  if (!setHtml(box, html)) return;
  const resetBtn = $("#btnResetLocalHysteria");
  if (resetBtn) resetBtn.addEventListener("click", openLocalHysteriaResetModal);
  const btn = $("#btnUpdateLocalHysteria");
  if (btn) btn.addEventListener("click", async () => {
    if (state.localHysteriaBusy) return;
    if (outdated && !confirm("确认更新本机 Hysteria 客户端到 " + latest + " 吗？本机各主机的 Hysteria 客户端会短暂重连，远程录制进程不受影响。")) return;
    state.localHysteriaBusy = true;
    renderLocalHysteria();
    try {
      const res = await api("POST", "api/remote-components/local-hysteria/update", {}, { timeoutMs: 20000 });
      toast((res && res.message) || "已开始更新本机 Hysteria");
      for (let i = 0; i < 40; i++) {
        await new Promise(r => setTimeout(r, 1500));
        await loadRemoteHosts();
        const st = state.localHysteria || {};
        if (st.state === "success" || st.state === "failed") break;
      }
    } catch (e) {
      toast((e && e.message) || "更新本机 Hysteria 失败", true);
    } finally {
      state.localHysteriaBusy = false;
      renderLocalHysteria();
    }
  });
}

function openLocalHysteriaResetModal() {
  if (state.localHysteriaBusy || state.localHysteriaResetBusy) return;
  openLrModal("重置本机 Hysteria",
    '<div class="alert warn"><b>重置风险提示：</b>将重新下载 Hysteria 官方最新版本并替换当前本机客户端。重置期间所有本机 Hysteria 隧道会短暂断开，正在通过远程主机录制的任务可能重连，远程主机上的 Agent 录制进程不受影响；若下载失败，将保留旧版本。</div>' +
    '<label class="check-inline" style="display:flex;align-items:center;gap:8px;margin-top:12px"><input type="checkbox" id="chkResetLocalHysteria"><span>我已了解风险，确认强制下载最新版本并重置 Hysteria 客户端</span></label>',
    '<button class="btn sm ghost" type="button" data-lr-modal-close="1">取消</button><button class="btn sm danger" type="button" id="btnConfirmResetLocalHysteria" disabled>重置</button>', true);
  const chk = $("#chkResetLocalHysteria");
  const confirmBtn = $("#btnConfirmResetLocalHysteria");
  if (chk && confirmBtn) chk.addEventListener("change", () => { confirmBtn.disabled = !chk.checked; });
  if (confirmBtn) confirmBtn.addEventListener("click", async () => {
    if (!chk || !chk.checked) return;
    confirmBtn.disabled = true; confirmBtn.textContent = "重置中…";
    state.localHysteriaResetBusy = true;
    closeLrModal();
    renderLocalHysteria();
    try {
      const res = await api("POST", "api/remote-components/local-hysteria/reset", {}, { timeoutMs: 20000 });
      toast((res && res.message) || "已开始重置本机 Hysteria");
      for (let i = 0; i < 50; i++) {
        await new Promise(r => setTimeout(r, 1500));
        await loadRemoteHosts();
        const st = state.localHysteria || {};
        if (st.state === "success" || st.state === "failed") break;
      }
    } catch (e) {
      toast((e && e.message) || "重置本机 Hysteria 失败", true);
    } finally {
      state.localHysteriaResetBusy = false;
      renderLocalHysteria();
    }
  });
}

function renderRemoteHosts(force) {
  const box = $("#remoteHostGrid");
  if (!box) return;
  const onboarding = $("#remoteOnboarding");
  const main = $("#remoteMain");
  const enabled = state.remoteFeatureEnabled === true;
  if (onboarding) onboarding.hidden = enabled;
  if (main) main.hidden = !enabled;
  if (enabled) renderLocalHysteria();
  if (!enabled) {
    const alerts = $("#remoteAlerts");
    if (alerts) setHtml(alerts, state.remoteError ? '<div class="alert bad">' + esc(state.remoteError) + "</div>" : "");
    renderRemoteOnboarding();
    return;
  }
  const list = state.remoteHosts || [];
  const t = state.remoteTotals || {};
  const totals = $("#remoteTotals");
  if (!force && totals && (totals.contains(document.activeElement) || box.contains(document.activeElement))) {
    state.remotePending = true;
    return;
  }
  setHtml(totals,
    '<div class="card"><h3>远程主机</h3><div class="big">' + esc(String(t.total || 0)) + '</div><div class="sub">已启用并在线 ' + esc(String(t.online || 0)) + " 台</div></div>" +
    '<div class="card"><h3>远程录制中</h3><div class="big">' + esc(String(t.active_recordings || 0)) + '</div><div class="sub">正在由远程主机录制的直播间</div></div>' +
    '<div class="card local-hysteria-card" id="remoteLocalHysteriaSlot"></div>' +
    '<div class="card remote-add-host-card"><h3>添加主机</h3><div class="sub">一键命令部署并绑定主机</div>' +
      '<div class="remote-add-host-actions"><button class="btn sm ghost" id="btnRemoteRefresh" type="button">刷新状态</button><button class="btn sm" id="btnAddRemoteHost" type="button">添加远程主机</button></div></div>');
  renderLocalHysteria();
  const refresh = $("#btnRemoteRefresh");
  if (refresh) refresh.addEventListener("click", () => loadRemoteHosts({ toastError: true }));
  const add = $("#btnAddRemoteHost");
  if (add) add.addEventListener("click", () => openEnrollModal(null));
  const existing = new Map($$(".remote-host-card", box).map(el => [el.dataset.hostId || "", el]));
  const desired = [];
  list.forEach(h => {
    const id = String(h.id || "");
    const html = remoteHostCardHtml(h);
    let el = existing.get(id);
    if (!el || el._lrHtml !== html) {
      const tpl = document.createElement("template");
      tpl.innerHTML = html.trim();
      const fresh = tpl.content.firstElementChild;
      if (fresh) { fresh._lrHtml = html; el = fresh; }
    }
    if (el) desired.push(el);
  });
  Array.from(box.children).forEach(ch => { if (!desired.includes(ch)) ch.remove(); });
  desired.forEach((el, index) => {
    if (box.children[index] !== el) box.insertBefore(el, box.children[index] || null);
  });
  const empty = $("#remoteEmpty");
  if (empty) empty.hidden = list.length > 0;
  if (!list.length) {
    const alerts = $("#remoteAlerts");
    if (alerts) setHtml(alerts, state.remoteError ? '<div class="alert bad">' + esc(state.remoteError) + "</div>" : "");
  }
}

async function loadRemoteHosts(opts) {
  if (state.loading.remote) {
    if (opts && (opts.manual || opts.toastError || opts.force)) state.refreshPending.remote = true;
    if (opts && opts.force) state.refreshPending.remoteForce = true;
    return;
  }
  state.loading.remote = true;
  try {
    const data = await api("GET", "api/remote-hosts", undefined, { timeoutMs: 30000 });
    const rev = Number(data.state_revision || 0);
    if (rev && rev < state.remoteRevision) return;
    if (rev) state.remoteRevision = Math.max(state.remoteRevision, rev);
    state.remoteFeatureEnabled = data.feature_enabled === true;
    state.localHysteria = data.local_hysteria || state.localHysteria;
    state.remoteHosts = Array.isArray(data.hosts) ? data.hosts : [];
    state.remoteTotals = data.totals || {};
    state.remoteDefaults = data.defaults || state.remoteDefaults;
    state.remoteError = "";
    state.remoteLoaded = true;
   renderRemoteHosts(!!(opts && opts.force));
  if (opts && opts.manual) toast("远程主机状态已刷新");
  } catch (e) {
    const raw = (e && e.message) ? e.message : "加载远程主机失败";
    state.remoteError = String(raw).indexOf("无法连接录制服务") >= 0
      ? "远程主机状态刷新超时或网络抖动，请稍后重试（已在线主机的录制任务不受影响）"
      : raw;
    // Do not leave a stale top banner when an in-flight request from a health or polling
    // tick fails while the host snapshot is already healthy.
    const alerts = $("#remoteAlerts");
    if (alerts) setHtml(alerts, state.remoteError ? '<div class="alert bad">' + esc(state.remoteError) + "</div>" : "");
    if (opts && opts.toastError) toast(state.remoteError, true);
  } finally {
    state.loading.remote = false;
    if (state.refreshPending.remote) {
      const force = state.refreshPending.remoteForce === true;
      state.refreshPending.remote = false;
      state.refreshPending.remoteForce = false;
      setTimeout(() => { loadRemoteHosts({ toastError: false, force: force }); }, 0);
    }
  }
}

function closeLrModal() {
  const root = $("#lrModalRoot");
  const wasOpen = !!(root && root.innerHTML);
  if (root) root.innerHTML = "";
  if (wasOpen && state.lrLastFocus && typeof state.lrLastFocus.focus === "function" && document.contains(state.lrLastFocus)) {
    try { state.lrLastFocus.focus(); } catch (e) {}
  }
  state.lrLastFocus = null;
}

function openLrModal(title, bodyHtml, footerHtml, wide) {
  const root = $("#lrModalRoot");
  if (!root) return;
  if (!root.innerHTML) state.lrLastFocus = document.activeElement;
  root.innerHTML = '<div class="lr-modal-mask" data-modal-mask="1"><div class="lr-modal' + (wide ? " wide" : "") + '" role="dialog" aria-modal="true">' +
    '<div class="lr-modal-head"><b>' + esc(title) + '</b><button type="button" class="modal-x" data-lr-modal-close="1" aria-label="关闭">&times;</button></div>' +
    '<div class="lr-modal-body">' + bodyHtml + '</div>' +
    '<div class="lr-modal-foot">' + (footerHtml || '<button type="button" class="btn sm ghost" data-lr-modal-close="1">关闭</button>') + "</div></div></div>";
  const modal = root.querySelector(".lr-modal");
  if (modal) {
    modal.setAttribute("tabindex", "-1");
    const focusables = $$('button:not([disabled]),[href],input:not([disabled]),select:not([disabled]),textarea:not([disabled]),[tabindex]:not([tabindex="-1"])', modal);
    const target = focusables.find(el => !el.hasAttribute("data-lr-modal-close")) || focusables[0] || modal;
    try { target.focus(); } catch (e) {}
  }
}

function hostById(id) {
  return (state.remoteHosts || []).find(h => String(h.id) === String(id)) || null;
}

function hostFormHtml(h) {
  const v = h || {};
  const def = state.remoteDefaults || {};
  const paired = !!(h && (h.paired === true || h.deploy_state === "paired"));
  const offline = paired && String(v.status || "") !== "online";
  const opDis = offline ? " disabled" : "";
  const pubAttr = paired ? " readonly" : "";
  const policy = paired
    ? (offline
      ? '<div class="alert warn" style="grid-column:1/-1">主机当前不在线，只能修改主机名称。运行配置需要主机实际在线后才能保存。</div>'
      : '<div class="alert info" style="grid-column:1/-1">修改运行配置会实时下发并由远端确认；已配对主机的公网地址已锁定，如需更换请删除后重新配对。</div>')
    : '<div class="alert info" style="grid-column:1/-1">未配对主机可先修改配置；公网地址变化时会重新生成匹配证书，配对时生效。</div>';
  const num = (key, val, min, max, step) => '<div class="form-row"><div class="label"><div class="name">' + esc(key.label) + '</div><div class="code">' + esc(key.code) + '</div></div><div class="control"><input type="number" data-rf="' + esc(key.id) + '" min="' + min + '" max="' + max + '" step="' + step + '" value="' + esc(String(val)) + '"><div class="help">' + esc(key.help || "") + "</div></div></div>";
  return '<div class="lr-form-grid">' +
    policy +
    '<label>主机名称<input type="text" data-rf="name" maxlength="40" value="' + esc(v.name || "") + '" placeholder="例如 东京 01"></label>' +
    '<label>公网地址（IPv4 或域名）<input type="text" data-rf="public_host" maxlength="253" value="' + esc(v.public_host || "") + '" placeholder="1.1.1.1" aria-label="公网地址"' + pubAttr + '></label>' +
    '<label>最大并发录制数<input type="number" data-rf="max_recordings" min="1" max="100" value="' + esc(String(v.max_recordings != null ? v.max_recordings : (def.max_recordings || 2))) + '"' + opDis + '></label>' +
    '<label>最低剩余空间（GB）<input type="number" data-rf="min_free_gb" min="0.5" max="1000" step="0.1" value="' + esc(String(v.min_free_gb != null ? v.min_free_gb : (def.min_free_gb || 5))) + '"' + opDis + '></label>' +
    '<label>Brutal 带宽上限（Mbps）<input type="number" data-rf="brutal_mbps" min="1" max="10000" value="' + esc(String(v.brutal_mbps != null ? v.brutal_mbps : (def.brutal_mbps || 50))) + '"' + opDis + '></label>' +
    '<label>Hysteria 监听端口（UDP）<input type="number" data-rf="listen_port" min="1024" max="65535" value="' + esc(String(v.listen_port != null ? v.listen_port : (def.listen_port || 24443))) + '"' + opDis + '></label>' +
    '<label>端口跳跃起点（UDP）<input type="number" data-rf="hop_start" min="1024" max="65535" value="' + esc(String(v.hop_start != null ? v.hop_start : (def.hop_start || 30000))) + '"' + opDis + '></label>' +
    '<label>端口跳跃终点（UDP）<input type="number" data-rf="hop_end" min="1024" max="65535" value="' + esc(String(v.hop_end != null ? v.hop_end : (def.hop_end || 30100))) + '"' + opDis + '></label>' +
    '<label>端口跳跃间隔（秒）<input type="number" data-rf="hop_interval_secs" min="5" max="300" value="' + esc(String(v.hop_interval_secs != null ? v.hop_interval_secs : (def.hop_interval_secs || 30))) + '"' + opDis + '></label>' +
    '<label>未 ACK 文件保留期（天）<input type="number" data-rf="unacked_ttl_days" min="1" max="30" value="' + esc(String(v.unacked_ttl_days != null ? v.unacked_ttl_days : 7)) + '"' + opDis + '></label>' +
    (h ? '<label class="check-inline" style="grid-column:1/-1"><input type="checkbox" data-rf="regenerate_salamander"' + opDis + '><span>重新生成 Salamander 混淆密码</span></label>' : "") +
    '<div class="help" style="grid-column:1/-1">Hysteria 2 使用每台主机独立自签 CA 校验证书、Salamander 混淆、端口跳跃与 Brutal 拥塞控制。修改网络参数会两阶段重载并在新隧道 22 秒内未建立时自动回滚。远程主机只要求 Linux x86_64 + systemd，全部运行时文件安装到 /opt/liverecsync。</div>' +
  "</div>";
}

function readHostForm(host) {
  const get = k => { const el = document.querySelector('[data-rf="' + k + '"]'); return el ? el.value : ""; };
  const num = (k, f) => { const v = Number(get(k)); return isFinite(v) ? v : f; };
  const full = {
    name: String(get("name") || "").trim(),
    public_host: String(get("public_host") || "").trim(),
    max_recordings: Math.trunc(num("max_recordings", 2)),
    min_free_gb: num("min_free_gb", 5),
    brutal_mbps: Math.trunc(num("brutal_mbps", 50)),
    listen_port: Math.trunc(num("listen_port", 24443)),
    hop_start: Math.trunc(num("hop_start", 30000)),
    hop_end: Math.trunc(num("hop_end", 30100)),
    hop_interval_secs: Math.trunc(num("hop_interval_secs", 30)),
    unacked_ttl_days: Math.max(1, Math.min(30, Math.trunc(num("unacked_ttl_days", 7)))),
  };
  const regen = document.querySelector('[data-rf="regenerate_salamander"]');
  if (!host) {
    if (regen) full.regenerate_salamander = !!regen.checked;
    return full;
  }
  const out = {};
  if (full.name !== String(host.name || "").trim()) out.name = full.name;
  if (full.public_host !== String(host.public_host || "").trim()) out.public_host = full.public_host;
  const numberKeys = ["max_recordings", "min_free_gb", "brutal_mbps", "listen_port", "hop_start", "hop_end", "hop_interval_secs", "unacked_ttl_days"];
  numberKeys.forEach(k => {
    if (Number(full[k]) !== Number(host[k])) out[k] = full[k];
  });
  if (regen && regen.checked) out.regenerate_salamander = true;
  return out;
}

function openHostEditor(host) {
  const editing = !!host;
  if (!editing) {
    // Adding is always a pairing flow; a host must not be persisted before pairing succeeds.
    openEnrollModal(null);
    return;
  }
  openLrModal(editing ? "编辑远程主机" : "添加远程主机",
    hostFormHtml(host),
   
    '<button class="btn sm ghost" type="button" data-lr-modal-close="1">取消</button>' +
    '<button class="btn sm" type="button" id="btnSaveHost">' + (editing ? "保存修改" : "创建并填写配对码") + "</button>");
  const btn = $("#btnSaveHost");
  if (btn) btn.addEventListener("click", async () => {
    const body = readHostForm(host);
    if (!Object.keys(body).length) { toast("没有需要保存的修改", true); return; }
    if (("name" in body) && !body.name) { toast("请填写主机名称", true); return; }
    if (("public_host" in body) && !body.public_host) { toast("请填写公网地址", true); return; }
    btn.disabled = true; btn.textContent = "保存中…";
    try {
      const res = editing
        ? await api("PUT", "api/remote-hosts/" + encodeURIComponent(host.id), body, { timeoutMs: 45000 })
        : await api("POST", "api/remote-hosts", body, { timeoutMs: 30000 });
      closeLrModal();
      toast(editing ? "远程主机配置已更新" : "远程主机已创建，请先安装 Agent 并填写配对码完成配对");
      await loadRemoteHosts();
    } catch (e) {
      toast((e && e.message) || "保存失败", true);
    btn.disabled = false; btn.textContent = editing ? "保存修改" : "创建并填写配对码";
    }
  });
}

function initFloatingWindow(modal, opts) {
  if (!modal) return;
  opts = opts || {};
  const KEY = opts.storageKey || "lr-floating-window-v1";
  const MARGIN = 8;
  const MIN_WIDTH = opts.minWidth || 520;
  const MIN_HEIGHT = opts.minHeight || 380;
  const DEFAULT_WIDTH = opts.defaultWidth || 1180;
  const DEFAULT_HEIGHT = opts.defaultHeight || 820;
  const HEAD_SELECTOR = opts.headSelector || ".lr-modal-head";
  const vw = () => Math.max(320, document.documentElement.clientWidth || window.innerWidth || 320);
  const vh = () => Math.max(300, document.documentElement.clientHeight || window.innerHeight || 300);
  const minW = () => Math.min(MIN_WIDTH, vw() - MARGIN * 2);
  const minH = () => Math.min(MIN_HEIGHT, vh() - MARGIN * 2);
  modal.classList.add("floating", "lr-float");
  modal.style.transform = "none";
  let cur = { x: 0, y: 0, w: 0, h: 0 };
  let maximized = false;
  const clamp = b => {
    const w = Math.min(Math.max(Number(b.w) || 920, minW()), Math.max(minW(), vw() - MARGIN * 2));
    const h = Math.min(Math.max(Number(b.h) || 640, minH()), Math.max(minH(), vh() - MARGIN * 2));
    const maxX = Math.max(MARGIN, vw() - w - MARGIN);
    const maxY = Math.max(MARGIN, vh() - h - MARGIN);
    const x = Math.min(Math.max(Number(b.x) || MARGIN, MARGIN), maxX);
    const y = Math.min(Math.max(Number(b.y) || MARGIN, MARGIN), maxY);
    return { x: Math.round(x), y: Math.round(y), w: Math.round(w), h: Math.round(h) };
  };
  const defaults = () => {
    const w = Math.max(minW(), Math.min(DEFAULT_WIDTH, vw() - 32));
    const h = Math.max(minH(), Math.min(DEFAULT_HEIGHT, vh() - 32));
    return clamp({ w: w, h: h, x: (vw() - w) / 2, y: (vh() - h) / 2 });
  };
  const apply = b => { cur = clamp(b); modal.style.left = cur.x + "px"; modal.style.top = cur.y + "px"; modal.style.width = cur.w + "px"; modal.style.height = cur.h + "px"; };
  const save = () => { try { localStorage.setItem(KEY, JSON.stringify(cur)); } catch (e) {} };
  let restored = null;
  try { restored = JSON.parse(localStorage.getItem(KEY) || "null"); } catch (e) {}
  apply(restored && Number.isFinite(Number(restored.w)) ? restored : defaults());

  const head = modal.querySelector(HEAD_SELECTOR);
  const maxBtn = opts.maxBtnSelector ? $(opts.maxBtnSelector) : null;
  const syncMax = () => { modal.classList.toggle("maximized", maximized); if (maxBtn) { maxBtn.textContent = maximized ? "还原" : "最大化"; maxBtn.setAttribute("aria-pressed", maximized ? "true" : "false"); } };
  const toggleMax = () => { maximized = !maximized; syncMax(); if (!maximized) apply(cur); };
  if (maxBtn) maxBtn.addEventListener("click", toggleMax);
  if (head) head.addEventListener("dblclick", e => { if (!e.target.closest("button,a,input,select")) toggleMax(); });
  const resetBtn = opts.resetBtnSelector ? $(opts.resetBtnSelector) : null;
  if (resetBtn) resetBtn.addEventListener("click", () => { maximized = false; syncMax(); try { localStorage.removeItem(KEY); } catch (e) {} apply(defaults()); });

  const begin = (mode, e) => {
    if (maximized || (e.button !== undefined && e.button !== 0)) return;
    if (mode === "drag" && e.target.closest("button,a,input,select,textarea")) return;
    const target = mode === "drag" ? head : e.currentTarget;
    if (!target) return;
    e.preventDefault();
    const start = { x: cur.x, y: cur.y, w: cur.w, h: cur.h, px: e.clientX, py: e.clientY };
    try { target.setPointerCapture(e.pointerId); } catch (_) {}
    document.body.classList.add("lr-window-interacting");
    const move = ev => {
      const dx = ev.clientX - start.px, dy = ev.clientY - start.py;
      if (mode === "drag") { apply({ x: start.x + dx, y: start.y + dy, w: start.w, h: start.h }); return; }
      let w = start.w, h = start.h, x = start.x, y = start.y;
      if (mode.includes("e")) w = start.w + dx;
      if (mode.includes("s")) h = start.h + dy;
      if (mode.includes("w")) w = start.w - dx;
      if (mode.includes("n")) h = start.h - dy;
      w = Math.min(Math.max(w, minW()), vw() - MARGIN * 2);
      h = Math.min(Math.max(h, minH()), vh() - MARGIN * 2);
      if (mode.includes("w")) x = start.x + start.w - w;
      if (mode.includes("n")) y = start.y + start.h - h;
      apply({ x: x, y: y, w: w, h: h });
    };
    const end = ev => {
      try { target.releasePointerCapture(ev.pointerId); } catch (_) {}
      target.removeEventListener("pointermove", move);
      target.removeEventListener("pointerup", end);
      target.removeEventListener("pointercancel", end);
      document.body.classList.remove("lr-window-interacting");
      save();
    };
    target.addEventListener("pointermove", move);
    target.addEventListener("pointerup", end);
    target.addEventListener("pointercancel", end);
  };
  if (head) head.addEventListener("pointerdown", e => begin("drag", e));
  modal.querySelectorAll(".lr-win-resize").forEach(handle => {
    handle.addEventListener("pointerdown", e => { e.stopPropagation(); begin(handle.dataset.dir || "se", e); });
    handle.addEventListener("dblclick", e => e.stopPropagation());
  });
  const onResize = () => { if (!modal.isConnected) { window.removeEventListener("resize", onResize); return; } if (!maximized) apply(cur); };
  window.addEventListener("resize", onResize);
}

function showAgentPanel(id) {
  const host = hostById(id);
  const title = "Agent 控制台 · " + ((host && host.name) || id);
  const src = "api/remote-hosts/" + encodeURIComponent(id) + "/agent-ui/asset/index.html";
  openLrModal(title,
    '<iframe id="agentPanelFrame" title="Agent 扩展面板" sandbox="allow-scripts allow-modals" src="' + esc(src) + '" referrerpolicy="no-referrer"></iframe>',
    '<span class="lr-win-tip">拖动标题栏移动 · 拖边缘或右下角调整大小 · 双击标题栏最大化/还原</span>' +
    '<button class="btn sm ghost" type="button" id="btnAgentPanelReset">重置窗口</button><button class="btn sm ghost" type="button" id="btnAgentPanelMax" aria-pressed="false">最大化</button><button class="btn sm" type="button" id="btnAgentPanelReload">重新加载</button><button class="btn sm ghost" type="button" data-lr-modal-close="1">关闭</button>', true);
  const modal = $("#lrModalRoot .lr-modal");
  if (modal) {
    const dirs = ["n", "e", "s", "w", "ne", "nw", "se", "sw"];
    modal.insertAdjacentHTML("beforeend", dirs.map(d => '<div class="lr-win-resize ' + d + '" data-dir="' + d + '" aria-hidden="true"></div>').join(""));
    initFloatingWindow(modal, {
      storageKey: "lr-agent-panel-window-v2", minWidth: 520, minHeight: 380, defaultWidth: 1180, defaultHeight: 820,
      headSelector: ".lr-modal-head", maxBtnSelector: "#btnAgentPanelMax", resetBtnSelector: "#btnAgentPanelReset",
    });
  }
  const frame = $("#agentPanelFrame");
  const panelPrefsKey = "lr-agent-panel-prefs:" + id;
  const panelPrefKeys = ["lr-agent-panel:log-refresh-ms", "lr-agent-panel:log-wrap", "lr-agent-panel:log-source"];
  const readPanelPrefs = () => {
    try {
      const v = JSON.parse(localStorage.getItem(panelPrefsKey) || "{}");
      return v && typeof v === "object" && !Array.isArray(v) ? v : {};
    } catch (_) { return {}; }
  };
  // Opaque-origin sandbox bridge: the Agent panel never shares App DOM/cookies/token.
  // Only the generic, namespaced Agent UI API and three bounded display preferences are brokered.
  const bridge = async (e) => {
    const d = e && e.data;
    if (!frame || !frame.isConnected || e.source !== frame.contentWindow || !d || d.source !== "liverecsync-agent-panel") return;
    if (d.type === "agent-pref-get") {
      try { frame.contentWindow.postMessage({ source: "liverecsync-host", type: "agent-prefs", ok: true, prefs: readPanelPrefs() }, "*"); } catch (_) {}
      return;
    }
    if (d.type === "agent-pref-set") {
      const key = String(d.key || ""), value = String(d.value == null ? "" : d.value);
      if (panelPrefKeys.includes(key) && value.length <= 256) {
        const prefs = readPanelPrefs();
        prefs[key] = value;
        try { localStorage.setItem(panelPrefsKey, JSON.stringify(prefs)); } catch (_) {}
      }
      return;
    }
    if (d.type !== "agent-api") return;
    const reply = (payload) => { try { frame.contentWindow.postMessage(Object.assign({ source: "liverecsync-host", type: "agent-api-result", id: d.id }, payload), "*"); } catch (_) {} };
    try {
      const rawPath = String(d.path || "");
      const method = String(d.method || "GET").toUpperCase();
      const base = "api/remote-hosts/" + encodeURIComponent(id) + "/agent-ui/";
      let target;
      if (rawPath === "manifest") {
        if (method !== "GET") throw new Error("不支持的方法");
        target = base + "manifest";
      } else {
        const [pathOnly, query] = rawPath.split("?", 2);
        const allowed = ["app-time", "tasks", "tasks/events", "tasks/detail", "tasks/app-events", "logs/sources", "logs", "files", "settings", "logs/clear", "logs/save"];
        const allowedMethod = (method === "GET" && pathOnly !== "logs/clear")
          || (method === "PUT" && pathOnly === "settings")
          || (method === "POST" && (pathOnly === "logs/clear" || pathOnly === "logs/save"));
        if (!allowed.includes(pathOnly) || !allowedMethod) throw new Error("面板接口不在允许范围");
        if (pathOnly === "app-time") target = "api/app-time";
        else if (pathOnly === "tasks/app-events") target = "api/remote-hosts/" + encodeURIComponent(id) + "/task-journal" + (query ? "?" + query : "");
        else if (pathOnly === "logs/save") target = "api/remote-hosts/" + encodeURIComponent(id) + "/save-logs";
        else target = base + "api/" + pathOnly + (query ? "?" + query : "");
      }
      let body;
      if (method === "PUT" || method === "POST") { try { body = JSON.parse(String(d.body || "{}")); } catch (_) { throw new Error("请求数据不是有效 JSON"); } }
      const res = await api(method, target, body, { timeoutMs: 30000 });
      reply({ ok: true, data: res });
    } catch (err) { reply({ ok: false, error: String((err && err.message) || err || "请求失败") }); }
  };
  window.addEventListener("message", bridge);
  const pushTheme = () => {
    if (!frame || !frame.contentWindow) return;
    const root = document.documentElement;
    const theme = (root.dataset.theme === "dark" || root.classList.contains("dark") || String(getComputedStyle(document.body).backgroundColor) === "rgb(11, 18, 32)") ? "dark" : "light";
    frame.contentWindow.postMessage({ source: "liverecsync-host", type: "theme", theme: theme }, "*");
  };
  if (frame) frame.addEventListener("load", () => { pushTheme(); setTimeout(pushTheme, 120); });
  const reload = $("#btnAgentPanelReload");
  if (reload) reload.addEventListener("click", () => { if (frame) frame.src = src + "?v=" + Date.now(); });
}

function showComponentUpdateModal(id) {
  const host = hostById(id);
  if (!host) return;
  const comps = Array.isArray(host.components) ? host.components : [];
  const pending = comps.filter(c => c && c.outdated === true);
  if (!pending.length) {
    toast("组件已经是最新版本，无需更新");
    return;
  }
  const rows = comps.map(c => {
    const can = c.outdated === true;
    const online = c.can_online_update === true;
    const checked = can && online;
    return '<label class="component-update-row' + (can ? " outdated" : " current") + '">' +
      '<input type="checkbox" data-component-id="' + esc(String(c.id || "")) + '"' + (checked ? " checked" : "") + (checked ? "" : " disabled") + '>' +
      '<span class="component-update-main"><b>' + esc(String(c.label || c.id || "")) + '</b>' +
      '<span class="component-update-version">' + esc(String(c.current || "未知")) + (can ? " → " + esc(String(c.latest || "未知")) : " · 已是最新") + '</span></span>' +
      '<span class="component-update-tag ' + (can ? (online ? "warn" : "bad") : "ok") + '">' + (can ? (online ? "可更新" : "需先手动引导") : "已是最新") + '</span>' +
      '</label>';
  }).join("");
  const oldAgent = comps.some(c => c && c.outdated === true && c.can_online_update !== true);
  const nonAgent = pending.some(c => c.id !== "agent");
  const note = oldAgent
    ? '<div class="alert warn">当前 Agent 版本过旧，不支持在线组件更新。请先下载最新部署包，在远程主机空闲时执行一次 <code>sudo bash install.sh</code>，之后再使用在线更新。</div>'
    : (nonAgent ? '<div class="alert info">按固定顺序更新：Agent → FFmpeg → Hysteria。Agent 将自行从 GitHub Releases 下载校验，FFmpeg 与 Hysteria 也由远程 Agent 直接从官方/BtbN 下载；失败按组件回退，已成功组件保留。</div>' : '<div class="alert info">Agent 将自行从 GitHub Releases 下载并校验最新版；不会经 App 传大文件，重启后自动接管正在运行的 FFmpeg，失败自动回滚。</div>');
  openLrModal("更新组件 · " + String(host.name || id),
    note + '<div class="component-update-list">' + rows + '</div>',
    '<button class="btn sm ghost" type="button" data-lr-modal-close="1">取消</button><button class="btn sm" type="button" id="btnComponentUpdateRun" disabled>开始更新所选</button>', true);
  const run = $("#btnComponentUpdateRun");
  const list = $("#lrModalRoot");
  const selected = () => Array.from(document.querySelectorAll('#lrModalRoot [data-component-id]:checked')).map(x => x.dataset.componentId);
  const refreshBtn = () => {
    if (!run) return;
    const sel = selected();
    run.disabled = !sel.length || oldAgent;
    run.textContent = oldAgent ? "需先手动引导" : (sel.length ? "开始更新所选（" + sel.length + "）" : "请选择组件");
  };
  if (list) list.onchange = refreshBtn;
  refreshBtn();
  if (run) run.addEventListener("click", () => {
    const sel = selected();
    if (!sel.length || oldAgent) return;
    closeLrModal();
    if (!confirm("确认更新所选组件：" + sel.join(" → ") + " 吗？将按 Agent → FFmpeg → Hysteria 顺序执行，失败按组件回退。")) return;
    remoteHostAction(id, "update_components", { components: sel });
  });
}

async function showOldFiles(id) {
  const host = hostById(id);
  openLrModal("检测旧文件 · " + ((host && host.name) || id),
    '<div id="oldFilesBox" class="diag-box">正在检测远程主机旧文件…</div>',
    '<button class="btn sm ghost" type="button" data-lr-modal-close="1">关闭</button><button class="btn sm" type="button" id="btnOldFilesRefresh">重新检测</button>', true);
  const load = async () => {
    const box = $("#oldFilesBox");
    if (!box) return;
    box.innerHTML = '<div class="muted">正在检测远程主机旧文件…</div>';
    try {
      const r = await api("GET", "api/remote-hosts/" + encodeURIComponent(id) + "/old-files", undefined, { timeoutMs: 30000 });
      const tasks = Array.isArray(r.tasks) ? r.tasks : [];
      const head = '<div class="alert ' + (Number(r.old_tasks) > 0 ? "warn" : "ok") + '"><b>保留期 ' + esc(String(r.ttl_days)) + ' 天，任务结束超过 ' + esc(String(r.warn_hours)) + ' 小时仍未拉回视为旧文件。</b> 当前旧文件任务 ' + esc(String(r.old_tasks)) + ' 个、未拉回分段 ' + esc(String(r.old_segments)) + ' 个（' + esc(fmtSize(r.old_bytes)) + '）；已过期清理记录 ' + esc(String(r.expired_tasks)) + ' 个。</div>';
      if (!tasks.length) {
        box.innerHTML = head + '<div class="muted">未发现未拉回的旧文件或过期记录。</div>';
      } else {
        box.innerHTML = head + '<div class="diag-list">' + tasks.map(t => {
          const expired = !!t.expired;
          const old = !!t.old && !expired;
          const label = expired ? (t.expiry_reason === "user_destroyed" ? "用户已销毁" : "已到期自动清理") : (old ? "旧文件" : "未到期");
          const cls = expired ? "bad" : (old ? "warn" : "ok");
          const ended = t.ended_at ? fmtTime(t.ended_at) : "—";
          const remaining = expired ? "—" : (Number(t.remaining_secs) > 0 ? fmtDur(t.remaining_secs) : "已到期");
          const name = t.display_name || t.anchor_name || "未知直播间";
          const actions = (!expired && Number(t.unacked_segments) > 0)
            ? '<div class="toolbar" style="margin:8px 0 0"><button class="btn sm" type="button" data-old-act="pull" data-task="' + esc(t.task_id) + '"' + (t.local_can_pull ? "" : " disabled title=\"本地缺少会话映射\"") + '>拉取</button><button class="btn sm ghost danger" type="button" data-old-act="destroy" data-task="' + esc(t.task_id) + '">销毁</button></div>'
            : "";
          return '<div class="diag-item ' + cls + '">' +
            '<div class="diag-head"><span class="diag-mark">' + (expired ? "✕" : (old ? "!" : "✓")) + '</span><b>' + esc(name) + '</b><span class="badge ' + (expired ? "failed" : (old ? "interrupted" : "completed")) + '">' + esc(label) + '</span></div>' +
            '<div class="diag-detail">任务 ID：<span class="mono">' + esc(t.task_id) + '</span> · 状态：' + esc(String(t.status || "")) + '<br>' +
            '未拉回：' + esc(String(t.unacked_segments || 0)) + ' 个分段，' + esc(fmtSize(t.unacked_bytes || 0)) + ' · 结束时间：' + esc(ended) + ' · 已结束：' + esc(fmtDur(t.age_secs || 0)) + ' · 距离过期：' + esc(remaining) +
            (expired ? '<br>过期时间：' + esc(fmtTime(t.expired_at)) + ' · 清理分段：' + esc(String(t.expired_segments || 0)) + ' 个，' + esc(fmtSize(t.expired_bytes || 0)) : '') +
            (t.local_pending_segments ? '<br>本地待拉回条目：' + esc(String(t.local_pending_segments)) + ' 个' : '') +
            '</div>' + actions + '</div>';
        }).join("") + '</div>';
      }
    } catch (e) {
      box.innerHTML = '<div class="alert bad">检测旧文件失败：' + esc((e && e.message) || "未知错误") + "</div>";
    }
  };
  const box = $("#oldFilesBox");
  if (box) box.addEventListener("click", async e => {
    const btn = e.target.closest("[data-old-act]");
    if (!btn) return;
    const act = btn.dataset.oldAct;
    const taskId = btn.dataset.task || "";
    if (!taskId) return;
    btn.disabled = true;
    try {
      if (act === "pull") {
        const res = await api("POST", "api/remote-hosts/" + encodeURIComponent(id) + "/old-files/" + encodeURIComponent(taskId) + "/pull", {}, { timeoutMs: 20000 });
        toast((res && res.message) || "已开始拉取旧文件");
      } else if (act === "destroy") {
        if (!confirm("确认销毁该任务在远程主机上尚未拉回的分段吗？销毁后无法恢复，本地对应缺失片段将无法合并。")) { btn.disabled = false; return; }
        const res = await api("POST", "api/remote-hosts/" + encodeURIComponent(id) + "/old-files/" + encodeURIComponent(taskId) + "/destroy", {}, { timeoutMs: 20000 });
        toast((res && res.message) || "已销毁远程旧文件");
      }
      setTimeout(load, 800);
    } catch (err) {
      toast((err && err.message) || "操作失败", true);
      btn.disabled = false;
    }
  });
  const rb = $("#btnOldFilesRefresh");
  if (rb) rb.addEventListener("click", load);
  load();
}

function showPullDiagnostic(id) {
  selfCheckUi.show(id);
}

async function showQuarantineFiles(id) {
  const host = hostById(id);
  if (state.quarantineTimer) { clearInterval(state.quarantineTimer); state.quarantineTimer = null; }
  if (!host) return;
  openLrModal("待确认文件 · " + (host.name || id),
    '<div id="quarantineBox" class="diag-box">正在读取待确认与隔离文件…</div>',
    '<button class="btn sm ghost" type="button" data-lr-modal-close="1">关闭</button><button class="btn sm ghost" type="button" id="btnOldFilesRefresh">检测旧文件</button><button class="btn sm" type="button" id="btnQuarantineRefresh">刷新</button>', true);
  const fmtRemain = (deadline, now) => {
    const s = Math.max(0, Number(deadline || 0) - Number(now || Math.floor(Date.now() / 1000)));
    const d = Math.floor(s / 86400), h = Math.floor(s % 86400 / 3600), m = Math.floor(s % 3600 / 60);
    return d > 0 ? d + "天 " + h + "小时" : h > 0 ? h + "小时 " + m + "分" : m + "分钟";
  };
  const paint = async () => {
    const box = $("#quarantineBox");
    if (!box) { if (state.quarantineTimer) { clearInterval(state.quarantineTimer); state.quarantineTimer = null; } return; }
    try {
      const r = await api("GET", "api/remote-hosts/" + encodeURIComponent(id) + "/quarantine", undefined, { timeoutMs: 15000 });
      if (!$("#quarantineBox")) return;
      const needsCleanup = x => x.status === "recovered" && x.cleanup_awaiting_confirm === true;
      const active = (r.reviews || []).filter(x => ["pending", "recovering"].includes(x.status) || needsCleanup(x));
      const history = (r.reviews || []).filter(x => !["pending", "recovering"].includes(x.status) && !needsCleanup(x)).slice(-12).reverse();
      let html = '<div class="alert ' + (active.length ? "warn" : "ok") + '"><b>' + (active.length ? "有 " + esc(String(active.length)) + " 个隔离分段等待确认" : "当前没有待确认的隔离分段") + "</b>" +
        (active.length ? "。不处理将在7天内到期自动销毁；手动拉回为原始抢救：不按 Agent 当初登记值验收，下载完整且与隔离证据 SHA-256 一致即保存为独立 .ts（未做播放校验）。原始保存后需确认清理，未确认时将在原保留到期时自动清理。" : "。") + "</div>";
      const shortSha = v => String(v || "").slice(0, 12);
      html += active.map(x => {
        const awaiting = needsCleanup(x);
        const forcedReady = x.status === "pending" && !!x.raw_download_path && x.raw_download_matches_evidence === false;
        const rawMode = x.raw_unverified === true;
        const modeLabel = x.recovery_mode === "manual_raw_forced" ? "强制保存当前下载（与证据不一致，未校验）" : x.recovery_mode === "manual_raw_evidence_matched" ? "原始保存（与隔离证据一致，未校验播放）" : x.recovery_mode === "manual_raw_no_evidence" ? "原始保存（无隔离证据可对照，未校验）" : rawMode ? "原始保存（未校验）" : "已验证恢复";
        let card = '<div class="card" style="margin-top:10px;padding:12px">' +
          '<div style="display:flex;gap:8px;align-items:center;flex-wrap:wrap"><b>' + esc((x.display_name || x.anchor_name || "未知直播间")) + ' · 分段 #' + esc(String(x.agent_seq)) + '</b><span class="badge ' + (awaiting ? "completed" : x.status === "recovering" ? "finalizing" : "interrupted") + '">' + (awaiting ? "已原始保存 · 待确认清理" : x.status === "recovering" ? "手动拉回中" : "隔离待确认") + '</span><span class="fill"></span><span class="muted">' + (awaiting ? "确认清理保留至约 " : "剩余约 ") + esc(fmtRemain(x.deadline, r.now)) + '</span></div>' +
          '<div class="muted mt8">' + esc(x.platform || "") + ' · ' + esc(fmtTime(x.started_at)) + ' · 登记 ' + esc(fmtSize(Number(x.size_bytes || 0))) + ' · 任务 ' + esc(String(x.task_id).slice(0, 16)) + '…</div>' +
          '<div class="mt8"><b>失败原因：</b>' + esc(x.message || x.reason || "—") + '　自动尝试 ' + esc(String(x.auto_attempts || 0)) + ' 次（完整性 ' + esc(String(x.integrity_failures || 0)) + '，无进展 ' + esc(String(x.no_progress_failures || 0)) + '）</div>';
        if (awaiting) {
          card += '<div class="alert ok mt8"><b>' + esc(modeLabel) + '</b><div class="mono mt8">' + esc(x.recovered_path || "") + '</div>' +
            '<div class="muted mt8">实际保存：' + esc(fmtSize(Number(x.recovered_size || 0))) + '（' + esc(String(x.recovered_size || 0)) + ' 字节） · SHA-256 <span class="mono">' + esc(shortSha(x.recovered_sha256)) + '…</span></div>' +
            '<div class="muted mt8">隔离证据：' + (x.evidence_sha256 ? esc(fmtSize(Number(x.evidence_size || 0))) + ' · SHA-256 <span class="mono">' + esc(shortSha(x.evidence_sha256)) + '…</span>' : "无") + (x.evidence_matches === true ? ' · <b>与本次下载一致</b>' : x.evidence_matches === false ? ' · <b>与本次下载不一致（已由你确认强制保存）</b>' : ' · 无对照证据') + '</div>' +
            '<div class="mt8">原证据与远端源文件暂时保留，<b>已保存的 .ts 不会因清理而删除</b>。不点确认时，将在原保留到期时自动清理。</div></div>';
        } else {
          card += '<div class="muted mt8">通知 Agent：' + esc(x.notify_state === "confirmed" ? "已确认并开始7天保护" : x.notify_state === "unsupported" ? "旧版 Agent 不支持，将等旧保留期清理" : x.notify_state === "failed" ? "同步失败，自动重试中" : "待同步") + (x.notified_at ? ' · ' + esc(fmtTime(x.notified_at)) : '') + ' · 手动尝试 ' + esc(String(x.manual_attempts || 0)) + ' 次</div>';
          if (x.evidence_sha256) card += '<div class="muted mt8">隔离证据实际 SHA-256：<span class="mono">' + esc(shortSha(x.evidence_sha256)) + '…</span> · ' + esc(String(x.evidence_size || 0)) + ' 字节</div>';
          if (x.last_error) card += '<div class="alert bad mt8">最近一次手动拉回：' + esc(x.last_error) + '</div>';
          if (forcedReady) card += '<div class="alert warn mt8"><b>当前下载与隔离证据不一致，尚未保存为 .ts。</b>新下载 ' + esc(String(x.raw_download_size || 0)) + ' 字节（SHA-256 <span class="mono">' + esc(shortSha(x.raw_download_sha256)) + '…</span>），隔离证据 ' + esc(String(x.evidence_size || 0)) + ' 字节。原证据未被覆盖；如你确认以当前下载为准，可强制保存为未校验原始文件。</div>';
        }
        card += '<div style="display:flex;gap:8px;flex-wrap:wrap;margin-top:10px">';
        if (awaiting) {
          card += '<button class="btn sm" type="button" data-qcleanup="' + esc(x.task_id) + '" data-qseq="' + esc(String(x.agent_seq)) + '">确认清理</button>';
        } else {
          card += '<button class="btn sm" type="button" data-qpull="' + esc(x.task_id) + '" data-qseq="' + esc(String(x.agent_seq)) + '"' + (x.status === "recovering" ? " disabled" : "") + '>' + (x.status === "recovering" ? "正在拉回…" : "拉回并保留 .ts（原始抢救）") + '</button>';
          if (forcedReady) card += '<button class="btn sm ghost" type="button" data-qforce="' + esc(x.task_id) + '" data-qseq="' + esc(String(x.agent_seq)) + '">仍然保存当前下载文件</button>';
          card += '<button class="btn sm ghost danger" type="button" data-qdestroy="' + esc(x.task_id) + '" data-qseq="' + esc(String(x.agent_seq)) + '"' + (x.status === "recovering" ? " disabled" : "") + '>销毁远端文件</button>';
        }
        return card + '</div></div>';
      }).join("");
      html += '<div class="muted mt16" style="font-size:12px">保存规则：手动拉回是原始抢救，不按 Agent 当初登记的大小、时长、哈希验收，只确认下载完整且与本地隔离证据的实际 SHA-256 一致；保存为独立 TS，不自动拼入已有 MP4，也不保证可播放。路径为“录像目录/远程失败文件/主机/平台/主播/日期/原文件前缀_缺段NNN.ts”。没有隔离证据时允许保存但会标注未校验；与证据不一致时默认不保存，需你明确选择“仍然保存当前下载文件”。原始保存后远端源文件与 .bad 证据先保留，确认清理后才删除；未确认则按原保留到期时间自动清理。</div>';
      if (history.length) html += '<details class="mt16"><summary>已处理历史（' + history.length + '）</summary>' + history.map(x => '<div class="diag-item"><b>' + esc(x.display_name || x.anchor_name) + ' · 分段 #' + esc(String(x.agent_seq)) + '</b>：' + esc(x.status === "recovered" ? (x.raw_unverified ? "已原始保存（未校验）" : "已验证恢复保存") + (x.source_cleanup_pending ? " · 清理远端中" : "") : x.status === "destroyed" ? "用户已销毁" : "到期已清理") + (x.recovered_path ? ' · <span class="mono">' + esc(x.recovered_path) + '</span>' : '') + '</div>').join("") + '</details>';
      const old = $("#oldFilesInline");
      let oldHtml = old ? old.outerHTML : '<div id="oldFilesInline"></div>';
      box.innerHTML = html + oldHtml;
      if (old) { const fresh = $("#oldFilesInline"); if (fresh) fresh.innerHTML = old.innerHTML; }
      $$('#quarantineBox [data-qpull]').forEach(b => b.addEventListener("click", async () => {
        if (!confirm("确认手动拉回这个隔离分段？\n这是原始抢救：不按 Agent 当初登记的大小、时长、哈希验收；只确认下载完整并与本地隔离证据的实际 SHA-256 一致。\n保存为独立 .ts，未做播放校验；保存成功后远端源文件和证据先保留，需点“确认清理”；未确认则按原保留到期时间自动清理。")) return;
        b.disabled = true; b.textContent = "正在提交…";
        try { const res = await api("POST", "api/remote-hosts/" + encodeURIComponent(id) + "/quarantine/" + encodeURIComponent(b.dataset.qpull) + "/" + encodeURIComponent(b.dataset.qseq) + "/pull", {}, { timeoutMs: 30000 }); toast((res && res.message) || "已开始手动拉回"); paint(); }
        catch (e) { toast((e && e.message) || "提交失败", true); b.disabled = false; b.textContent = "拉回并保留 .ts（原始抢救）"; }
      }));
      $$('#quarantineBox [data-qforce]').forEach(b => b.addEventListener("click", async () => {
        if (!confirm("当前下载文件与隔离证据的 SHA-256 不一致。\n仍然把当前下载文件保存为原始 .ts？将标记为“强制保存、未校验”，原证据不会被覆盖；远端源文件和证据仍保留到确认清理。")) return;
        b.disabled = true; b.textContent = "正在保存…";
        try { const res = await api("POST", "api/remote-hosts/" + encodeURIComponent(id) + "/quarantine/" + encodeURIComponent(b.dataset.qforce) + "/" + encodeURIComponent(b.dataset.qseq) + "/force-raw", {}, { timeoutMs: 30000 }); toast((res && res.message) || "已保存当前下载文件"); paint(); }
        catch (e) { toast((e && e.message) || "强制保存失败", true); b.disabled = false; b.textContent = "仍然保存当前下载文件"; }
      }));
      $$('#quarantineBox [data-qcleanup]').forEach(b => b.addEventListener("click", async () => {
        if (!confirm("确认清理该分段？\n将通知 Agent 删除远端源文件，并在 Agent 确认后删除本地 .bad 隔离证据。\n已保存的 .ts 不会被删除。")) return;
        b.disabled = true; b.textContent = "正在确认…";
        try { const res = await api("POST", "api/remote-hosts/" + encodeURIComponent(id) + "/quarantine/" + encodeURIComponent(b.dataset.qcleanup) + "/" + encodeURIComponent(b.dataset.qseq) + "/cleanup", {}, { timeoutMs: 30000 }); toast((res && res.message) || "已确认清理"); loadRemoteHosts(); paint(); }
        catch (e) { toast((e && e.message) || "确认清理失败", true); b.disabled = false; b.textContent = "确认清理"; }
      }));
      $$('#quarantineBox [data-qdestroy]').forEach(b => b.addEventListener("click", async () => {
        if (!confirm("确认销毁该隔离分段的远程源文件？只销毁这一个分段，不删除其他未确认文件。\n销毁后不可恢复，本地隔离证据同步清理。")) return;
        b.disabled = true; b.textContent = "正在销毁…";
        try { const res = await api("POST", "api/remote-hosts/" + encodeURIComponent(id) + "/quarantine/" + encodeURIComponent(b.dataset.qdestroy) + "/" + encodeURIComponent(b.dataset.qseq) + "/destroy", {}, { timeoutMs: 30000 }); toast((res && res.message) || "已销毁"); loadRemoteHosts(); paint(); }
        catch (e) { toast((e && e.message) || "销毁失败", true); b.disabled = false; b.textContent = "销毁远端文件"; }
      }));
    } catch (e) {
      if ($("#quarantineBox")) $("#quarantineBox").innerHTML = '<div class="alert bad">读取待确认文件失败：' + esc((e && e.message) || "未知错误") + "</div>";
    }
  };
  const loadOld = async () => {
    const old = $("#oldFilesInline"); if (!old) return;
    old.innerHTML = '<div class="muted mt12">正在检测远程旧文件…</div>';
    try {
      const r = await api("GET", "api/remote-hosts/" + encodeURIComponent(id) + "/old-files", undefined, { timeoutMs: 30000 });
      const tasks = Array.isArray(r.tasks) ? r.tasks : [];
      old.innerHTML = '<div class="mt16"><b>旧文件检测：</b><span class="muted">超24小时未拉回任务 ' + esc(String(r.old_tasks || 0)) + '，旧分段 ' + esc(String(r.old_segments || 0)) + '，共 ' + esc(fmtSize(Number(r.old_bytes || 0))) + '；旧文件检测仅提供概况，隔离处理以上方待确认列表为准。</span></div>' +
        tasks.filter(t => t.unacked_segments > 0).slice(0, 20).map(t => '<div class="diag-item"><b>' + esc(t.anchor_name || ("任务 " + String(t.task_id).slice(0, 12))) + '</b>：未确认 ' + esc(String(t.unacked_segments)) + ' 段 · ' + esc(fmtSize(Number(t.unacked_bytes || 0))) + (t.expired ? ' · 已过期/销毁' : '') + '</div>').join("");
    } catch (e) { old.innerHTML = '<div class="alert bad mt12">检测旧文件失败：' + esc((e && e.message) || "未知错误") + "</div>"; }
  };
  const qr = $("#btnQuarantineRefresh"); if (qr) qr.addEventListener("click", paint);
  const ob = $("#btnOldFilesRefresh"); if (ob) ob.addEventListener("click", loadOld);
  paint(); state.quarantineTimer = setInterval(paint, 2000);
}

async function remoteHostAction(id, action, extra) {
  if (state.remoteBusy.has(id)) return;
  state.remoteBusy.add(id);
  // 立即重绘让按钮进入忙碌态并释放原按钮焦点；否则 renderRemoteHosts 的
  // “焦点在主机卡片内不重绘”保护会把停用/启用后的更新挂起，直到用户点到别处。
  renderRemoteHosts(true);
  try {
    const res = await api("POST", "api/remote-hosts/" + encodeURIComponent(id) + "/action", Object.assign({ action: action }, extra || {}), { timeoutMs: 30000 });
    const actionTitles = { enable: "远程主机已启用", disable: "远程主机已停用", test: "远程主机连接测试完成" };
    const hostForToast = hostById(id);
    const hostLabel = (hostForToast && hostForToast.name) || "远程主机";
    if ((action === "enable" || action === "disable") && res && res.ok !== false && hostForToast) {
      // 先用服务端已确认的结果更新当前卡片，再强制拉取完整状态（含修订号校验）。
      hostForToast.enabled = action === "enable";
      renderRemoteHosts(true);
    }
    toast((res && res.message) || (hostLabel + " 操作已完成"), false,
      { title: actionTitles[action] || "远程主机操作完成", source: "远程主机", key: "remote-host:" + id + ":" + action + ":" + Date.now(), timeout: 4500 });
    await loadRemoteHosts({ force: true });
  } catch (e) {
    toast((e && e.message) || "操作失败", true);
    await loadRemoteHosts({ force: true });
  } finally {
    state.remoteBusy.delete(id);
    renderRemoteHosts(true);
  }
}

async function deleteRemoteHostFlow(host, force) {
  const id = String(host.id || "");
  if (!host.enabled && !host.deletion_requested) {
    if (force) {
      if (!confirm("确认放弃这台主机上所有未拉回的 TS 片段并强制删除本地配置吗？此操作不会清理远端程序。")) return;
      if (!confirm("再次确认：未拉回的远程片段将无法恢复。继续强制删除？")) return;
    }
    try {
      const res = await api("DELETE", "api/remote-hosts/" + encodeURIComponent(id), { force: !!force, confirm_switch: false }, { timeoutMs: 15000 });
      toast((res && res.message) || ("远程主机「" + (host.name || host.id) + "」配置已删除"), false,
        { title: "远程主机配置已删除", source: "远程主机", key: "remote-host-delete:" + id, timeout: 4500 });
      await loadRemoteHosts();
      return;
    } catch (e) {
      if (e && e.code === "active_tasks_need_confirm") {
        if (!confirm("该主机仍有进行中的远程录制任务。确认后将把对应直播间切换到本地兜底，待收尾 TS 拉回并合并后自动删除主机配置。继续吗？")) return;
        try {
          const res2 = await api("DELETE", "api/remote-hosts/" + encodeURIComponent(id), { force: false, confirm_switch: true }, { timeoutMs: 15000 });
          toast((res2 && res2.message) || "已切换为本地兜底，正在收尾");
          await loadRemoteHosts();
        } catch (e2) { toast((e2 && e2.message) || "删除失败", true); }
      } else {
        toast((e && e.message) || "删除失败", true);
      }
    }
    return;
  }
  if (host.enabled) { toast("请先停用远程主机，再执行删除", true); return; }
  toast(host.delete_block_reason || "主机正在删除收尾中", true);
}

function openEnrollModal(host) {
  const h = host || {};
  const existingId = String(h.id || "");
  const draft = {
    name: String(h.name || "香港"),
    public_host: String(h.public_host || ""),
    max_recordings: String(h.max_recordings != null ? h.max_recordings : 2),
    min_free_gb: String(h.min_free_gb != null ? h.min_free_gb : 5),
    brutal_mbps: String(h.brutal_mbps != null ? h.brutal_mbps : 50),
    listen_port: String(h.listen_port != null ? h.listen_port : 24443),
    hop_start: String(h.hop_start != null ? h.hop_start : 30000),
    hop_end: String(h.hop_end != null ? h.hop_end : 30100),
    hop_interval_secs: String(h.hop_interval_secs != null ? h.hop_interval_secs : 30),
    unacked_ttl_days: String(h.unacked_ttl_days != null ? h.unacked_ttl_days : 7),
    enroll_port: "17891",
    pairing_code: "",
    enroll_fingerprint: "",
    step: 1,
  };
  const steps = [
    { n: 1, title: "主机" },
    { n: 2, title: "主机设置" },
    { n: 3, title: "安装与配对" },
  ];
  const stepBar = () => '<div class="enroll-stepper">' + steps.map(s => '<div class="enroll-step ' + (draft.step === s.n ? "active" : (draft.step > s.n ? "done" : "")) + '"><span>' + s.n + '</span><b>' + s.title + "</b></div>").join("") + "</div>";
  const input = (id, label, type, val, attrs) => '<label>' + label + '<input id="' + id + '" type="' + (type || "text") + '" value="' + esc(String(val)) + '" ' + (attrs || "") + "></label>";
  const modalTitle = "添加远程主机";
  let go = () => {};
  const render = () => {
    let body = stepBar();
    let footer = '<button class="btn sm ghost" type="button" id="btnEnrollCancel">取消</button>';
    if (draft.step === 1) {
      body += '<div class="enroll-step-panel"><div class="alert info"><b>第 1 步：填写主机信息</b><br>远程主机会从 GitHub Releases 下载并安装 Agent、Hysteria 2、FFmpeg/ffprobe。</div>' +
        '<div class="lr-form-grid enroll-grid">' +
        (existingId ? '<input id="enrollExistingHostId" type="hidden" value="' + esc(existingId) + '">' : '') +
        input("enrollName", '主机名称 <span class="req-star">必填</span>', "text", draft.name, 'maxlength="40" placeholder="香港" aria-required="true"') +
        input("enrollHost", '公网地址（IPv4 或域名） <span class="req-star">必填</span>', "text", draft.public_host, 'maxlength="253" placeholder="1.1.1.1" aria-required="true"') +
        '</div>' +
        '<div class="enroll-requirements"><h4>远程主机系统要求与权限</h4><ul>' +
        '<li>Linux x86_64，需使用 systemd；需 root 权限执行安装命令。</li>' +
        '<li>运行时文件安装到 <code>/opt/liverecsync</code>，并注册 <code>liverecsync-agent</code>、<code>liverecsync-hysteria</code> 系统服务。</li>' +
        '<li>需要能够访问 GitHub Releases 以下载安装脚本、Agent 与组件。</li>' +
        '<li>需要放行 UDP 监听端口与端口跳跃范围，以及临时配对端口 TCP 17891。</li>' +
        '<li>主机将写入端口跳跃防火墙规则；安装脚本需要 root 权限。</li></ul></div></div>';
      footer += '<button class="btn sm" type="button" id="btnEnrollNext">下一步：主机设置</button>';
    } else if (draft.step === 2) {
      body += '<div class="enroll-step-panel"><div class="alert info"><b>第 2 步：主机设置</b><br>设置录制并发、磁盘保护与 Hysteria 2 网络参数。</div>' +
        '<div class="lr-form-grid enroll-grid">' +
        input("enrollMaxRecordings", "最大并发录制数", "number", draft.max_recordings, 'min="1" max="100"') +
        input("enrollMinFreeGb", "最低剩余空间（GB）", "number", draft.min_free_gb, 'min="0.5" max="1000" step="0.1"') +
        input("enrollBrutalMbps", "Brutal 带宽上限（Mbps）", "number", draft.brutal_mbps, 'min="1" max="10000"') +
        input("enrollListenPort", "Hysteria 监听端口（UDP）", "number", draft.listen_port, 'min="1024" max="65535"') +
        input("enrollHopStart", "端口跳跃起点（UDP）", "number", draft.hop_start, 'min="1024" max="65535"') +
        input("enrollHopEnd", "端口跳跃终点（UDP）", "number", draft.hop_end, 'min="1024" max="65535"') +
        input("enrollHopInterval", "端口跳跃间隔（秒）", "number", draft.hop_interval_secs, 'min="5" max="300"') +
        input("enrollTtlDays", "未 ACK 文件保留期（天）", "number", draft.unacked_ttl_days, 'min="1" max="30"') +
        '</div><div class="help" style="margin-top:10px">修改网络参数时，Agent 会两阶段重载；若新隧道 22 秒内未建立会自动回滚。</div></div>';
      footer += '<button class="btn sm ghost" type="button" id="btnEnrollPrev">上一步</button><button class="btn sm" type="button" id="btnEnrollNext">下一步：安装与配对</button>';
    } else {
      const installCmd = "curl -fsSL https://github.com/reichou1989/LiveRecSync/releases/latest/download/install-agent.sh | sudo bash";
      const enrollCmd = "sudo /opt/liverecsync/bin/liverecsync-agent enroll";
      body += '<div class="enroll-step-panel"><div class="alert info"><b>第 3 步：安装命令、开放端口与配对</b><br>配对成功前不会创建主机卡片；取消或失败不会留下无效主机。</div>' +
        '<div class="about-desc"><b>1. 在远程主机以 root 执行一键安装命令：</b></div><pre class="remote-command">' + esc(installCmd) + '</pre>' +
        '<div class="enroll-copy-row"><button class="btn sm ghost" type="button" id="btnEnrollCopyInstall">复制安装命令</button></div>' +
        '<div class="about-desc"><b>2. 安装完成后生成一次性配对码：</b></div><pre class="remote-command">' + esc(enrollCmd) + '</pre>' +
        '<div class="enroll-copy-row"><button class="btn sm ghost" type="button" id="btnEnrollCopyCode">复制配对命令</button></div>' +
        '<div class="enroll-requirements"><h4>需要主机开放的端口</h4><ul>' +
        '<li>云安全组/主机防火墙放行 <b>TCP 17891</b>（临时配对端口，配对完成后可关闭）。</li>' +
        '<li>放行 <b>UDP ' + esc(draft.listen_port) + '</b>（Hysteria 监听端口）。</li>' +
        '<li>放行 <b>UDP ' + esc(draft.hop_start) + '–' + esc(draft.hop_end) + '</b>（端口跳跃范围）。</li></ul></div>' +
        '<div class="lr-form-grid enroll-grid enroll-final-grid">' +
        input("enrollPort", "临时配对端口", "number", draft.enroll_port, 'min="1" max="65535" placeholder="17891"') +
        input("enrollCode", '<span class="req-inline">一次性配对码<span class="req-star">必填</span></span>', "text", draft.pairing_code, 'maxlength="128" autocomplete="off" placeholder="粘贴 pairing_code" aria-required="true"') +
        input("enrollFingerprint", '<span class="req-inline">配对证书指纹<span class="req-star">必填</span></span>', "text", draft.enroll_fingerprint, 'maxlength="80" autocomplete="off" spellcheck="false" placeholder="粘贴 enroll_fingerprint" aria-required="true"') +
        '</div><div class="help" style="margin-top:10px">请保持远程主机终端执行 enroll 时处于打开状态，并将终端显示的 pairing_code 与 enroll_fingerprint 都粘贴到上方。指纹用于确认连接的是这台主机，不能省略。</div></div>';
      footer += '<button class="btn sm ghost" type="button" id="btnEnrollPrev">上一步</button><button class="btn sm" type="button" id="btnEnrollSubmit">' + (existingId ? "配对" : "配对并添加主机") + '</button>';
    }
    openLrModal(modalTitle, body, footer, true);
    const cancel = $("#btnEnrollCancel"); if (cancel) cancel.addEventListener("click", closeLrModal);
    const prev = $("#btnEnrollPrev"); if (prev) prev.addEventListener("click", () => { saveStepInputs(); draft.step = Math.max(1, draft.step - 1); render(); });
    const next = $("#btnEnrollNext"); if (next) next.addEventListener("click", () => { if (!saveStepInputs()) return; draft.step = Math.min(3, draft.step + 1); render(); });
    const copyText = (text, msg) => copyToClipboard(text).then(() => toast(msg)).catch(() => toast("复制失败，请手动选择命令", true));
    const installCopyEl = $("#btnEnrollCopyInstall");
    const enrollCopyEl = $("#btnEnrollCopyCode");
    if (installCopyEl) installCopyEl.addEventListener("click", () => copyText("curl -fsSL https://github.com/reichou1989/LiveRecSync/releases/latest/download/install-agent.sh | sudo bash", "安装命令已复制"));
    if (enrollCopyEl) enrollCopyEl.addEventListener("click", () => copyText("sudo /opt/liverecsync/bin/liverecsync-agent enroll", "配对命令已复制"));
    const submit = $("#btnEnrollSubmit");
    if (submit) submit.addEventListener("click", async () => {
      if (!saveStepInputs()) return;
      if (!draft.public_host) { toast("请填写公网地址", true); draft.step = 1; render(); return; }
      if (!draft.pairing_code) { toast("请填写一次性配对码", true); const el = $("#enrollCode"); if (el) { el.focus(); el.classList.add("field-invalid"); } return; }
      const fp = String(draft.enroll_fingerprint || "").replace(/[\s:]/g, "");
      if (!/^[0-9a-fA-F]{64}$/.test(fp)) { toast("请填写终端显示的 64 位配对证书指纹", true); const el = $("#enrollFingerprint"); if (el) { el.focus(); el.classList.add("field-invalid"); } return; }
      submit.disabled = true; submit.textContent = "配对中…";
      try {
        const body = {
          name: String(draft.name || "香港").trim() || "香港",
          public_host: String(draft.public_host || "").trim(), enroll_port: Number(draft.enroll_port) || 17891, pairing_code: String(draft.pairing_code || "").trim(),
          enroll_fingerprint: fp,
          max_recordings: Math.max(1, Math.min(100, Number(draft.max_recordings) || 2)),
          min_free_gb: Number(draft.min_free_gb) || 5,
          brutal_mbps: Math.max(1, Math.min(10000, Number(draft.brutal_mbps) || 50)),
          listen_port: Number(draft.listen_port) || 24443,
          hop_start: Number(draft.hop_start) || 30000,
          hop_end: Number(draft.hop_end) || 30100,
          hop_interval_secs: Number(draft.hop_interval_secs) || 30,
          unacked_ttl_days: Number(draft.unacked_ttl_days) || 7,
        };
        if (existingId) body.existing_host_id = existingId;
        const res = await api("POST", existingId ? ("api/remote-hosts/" + encodeURIComponent(existingId) + "/enroll") : "api/remote-hosts/enroll", body, { timeoutMs: 40000 });
        closeLrModal();
        toast((res && res.message) || "配对成功，主机已创建");
        await loadRemoteHosts();
      } catch (e) {
        toast((e && e.message) || "现场配对失败", true);
        submit.disabled = false; submit.textContent = existingId ? "配对" : "配对并添加主机";
      }
    });
  };
  const saveStepInputs = () => {
    const val = id => { const el = $("#" + id); return el ? el.value : ""; };
    if (draft.step === 1) {
      draft.name = String(val("enrollName") || "香港").trim() || "香港";
      draft.public_host = String(val("enrollHost") || "").trim();
      const nameEl = $("#enrollName"), hostEl = $("#enrollHost");
      if (nameEl) nameEl.classList.remove("field-invalid"); if (hostEl) hostEl.classList.remove("field-invalid");
      if (!draft.public_host) { toast("请填写公网地址", true); if (hostEl) { hostEl.focus(); hostEl.classList.add("field-invalid"); } return false; }
    } else if (draft.step === 2) {
      draft.max_recordings = String(val("enrollMaxRecordings") || 2);
      draft.min_free_gb = String(val("enrollMinFreeGb") || 5);
      draft.brutal_mbps = String(val("enrollBrutalMbps") || 50);
      draft.listen_port = String(val("enrollListenPort") || 24443);
      draft.hop_start = String(val("enrollHopStart") || 30000);
      draft.hop_end = String(val("enrollHopEnd") || 30100);
      draft.hop_interval_secs = String(val("enrollHopInterval") || 30);
      draft.unacked_ttl_days = String(val("enrollTtlDays") || 7);
      const a = Number(draft.hop_start), b = Number(draft.hop_end), lp = Number(draft.listen_port);
      if (!(a >= 1024 && b >= a && lp >= 1024 && lp <= 65535)) { toast("请检查监听端口与端口跳跃范围", true); return false; }
    } else {
      draft.enroll_port = String(val("enrollPort") || 17891);
      draft.pairing_code = String(val("enrollCode") || "").trim();
      draft.enroll_fingerprint = String(val("enrollFingerprint") || "").trim();
    }
    return true;
  };
  render();
}

function copyToClipboard(text) {
  const value = String(text == null ? "" : text);
  const fallback = async () => {
    const ta = document.createElement("textarea");
    ta.value = value;
    ta.setAttribute("readonly", "");
    ta.style.position = "fixed";
    ta.style.left = "-9999px";
    ta.style.top = "0";
    ta.style.opacity = "0";
    document.body.appendChild(ta);
    const selection = document.getSelection();
    const previous = selection && selection.rangeCount ? selection.getRangeAt(0) : null;
    ta.focus();
    ta.select();
    ta.setSelectionRange(0, value.length);
    let ok = false;
    try { ok = document.execCommand("copy"); } catch (e) { ok = false; }
    try {
      const copied = await navigator.clipboard.readText().catch(() => null);
      if (copied === value) ok = true;
    } catch (e) {}
    if (selection) {
      selection.removeAllRanges();
      if (previous) selection.addRange(previous);
    }
    ta.remove();
    if (!ok) throw new Error("clipboard unavailable");
  };
  return Promise.resolve().then(async () => {
    if (navigator.clipboard && typeof navigator.clipboard.writeText === "function") {
      try { await navigator.clipboard.writeText(value); return; } catch (e) {}
    }
    return fallback();
  });
}
function initRemoteUi() {
  const overviewRemoteCard = $("#cFfmpegState") ? $("#cFfmpegState").closest(".card") : null;
  const openRemoteFromOverview = () => {
    if (!state.remoteFeatureEnabled || state.view !== "home") return;
    const sel = window.getSelection ? String(window.getSelection() || "") : "";
    if (sel.trim()) return;
    switchView("remote");
  };
  if (overviewRemoteCard) {
    overviewRemoteCard.addEventListener("click", openRemoteFromOverview);
    overviewRemoteCard.addEventListener("keydown", e => {
      if (e.key === "Enter" || e.key === " ") {
        if (!state.remoteFeatureEnabled) return;
        e.preventDefault();
        openRemoteFromOverview();
      }
    });
  }
  const remoteMain = $("#remoteMain");
  if (remoteMain) remoteMain.addEventListener("focusout", () => {
    setTimeout(() => {
      if (state.remotePending && state.view === "remote" && !remoteMain.contains(document.activeElement)) {
        state.remotePending = false;
        renderRemoteHosts();
      }
    }, 0);
  });
  const grid = $("#remoteHostGrid");
  if (grid) grid.addEventListener("click", e => {
    const dismiss = e.target && e.target.closest ? e.target.closest("[data-dismiss-remote-warning]") : null;
    if (dismiss) { e.preventDefault(); e.stopPropagation(); dismissRemoteWarning(dismiss); return; }
    const btn = e.target.closest("[data-ract]");
    if (!btn) return;
    const id = btn.dataset.id || "";
    const host = hostById(id);
    if (!host) return;
    const act = btn.dataset.ract;
    if (act === "agent-panel") showAgentPanel(id);
    else if (act === "self-check" || act === "pull-check") showPullDiagnostic(id);
    else if (act === "quarantine" || act === "old-files") showQuarantineFiles(id);
    else if (act === "edit") openHostEditor(host);
    else if (act === "upgrade") {
      showComponentUpdateModal(id);
    }
    else if (act === "test") remoteHostAction(id, "test");
    else if (act === "enable") remoteHostAction(id, "enable");
    else if (act === "disable") remoteHostAction(id, "disable");
    else if (act === "delete") deleteRemoteHostFlow(host, false);
    else if (act === "force-delete") deleteRemoteHostFlow(host, true);
  });
  const modalRoot = $("#lrModalRoot");
  if (modalRoot) modalRoot.addEventListener("click", e => {
    if (e.target && e.target.getAttribute && e.target.getAttribute("data-modal-mask") === "1") {
      return; // locked modal: ignore clicks on the dimmed backdrop
    }
    const close = e.target && e.target.closest ? e.target.closest("[data-lr-modal-close]") : null;
    if (close) closeLrModal();
  });
  const roomMode = $("#roomMode");
  if (roomMode) roomMode.addEventListener("change", () => {
    state.roomMode = roomMode.value || "";
    renderRooms(true);
  });
  // Modal overlays are locked: only explicit modal buttons/X may close them.
}

/* 通知模块统一跳转：只接受后端白名单动作，交给现有页面/弹窗完成处理。 */
async function navigateNotificationAction(action) {
  const route = String((action && action.route) || "");
  if (route === "settings_logs") {
    settingsState.group = "logs";
    if (!switchView("settings")) return false;
    applySettingsGroup();
    return true;
  }
  if (route === "settings") return switchView("settings");
  if (["home", "rooms", "logs", "files"].includes(route)) return switchView(route);
  if (["remote", "remote_quarantine", "remote_selfcheck", "remote_oldfiles", "remote_upgrade"].includes(route)) {
    if (!switchView("remote")) return false;
    const id = String((action && action.host_id) || "");
    if (!id) return true;
    if (!hostById(id)) {
      try { await loadRemoteHosts({ toastError: false }); } catch (_) {}
    }
    if (!hostById(id)) {
      toast("主机配置已不存在或事项已处理", true);
      return true;
    }
    if (route === "remote_quarantine") await showQuarantineFiles(id);
    else if (route === "remote_oldfiles") {
      await showQuarantineFiles(id);
      setTimeout(() => { const b = $("#btnOldFilesRefresh"); if (b) b.click(); }, 120);
    } else if (route === "remote_selfcheck") showPullDiagnostic(id);
    else if (route === "remote_upgrade") showComponentUpdateModal(id);
    return true;
  }
  return false;
}

/* 真实页面高亮导览：仅提示气泡接收按钮；第一步真实卡片通过遮罩缺口可点击，后续步骤拦截对实际页面的误操作。 */
const onboardingRoot = $("#onboardingRoot");
if (onboardingRoot) onboardingRoot.addEventListener("click", e => {
  const t = e.target;
  if (!t || !t.closest) return;
  if (t.closest("[data-tour-confirm-current]")) { onboardingConfirmCurrentDirectory(); return; }
  if (t.closest("[data-tour-retry-storage]")) { onboardingRetryStorage(); return; }
  if (t.closest("[data-tour-next]")) { onboardingTourNext(); return; }
  if (t.closest("[data-tour-back]")) { onboardingTourBack(); return; }
  if (t.closest("[data-tour-skip]")) { onboardingSkip(); return; }
  if (t.closest("[data-tour-complete]")) { onboardingComplete(); return; }
});
document.addEventListener("keydown", e => {
  const root = $("#onboardingRoot");
  if (!root || root.hidden || !ONBOARDING_TOUR.active) return;
  if (e.key === "Escape") {
    // 引导只能通过明确的按钮结束/推进；Esc 不会关闭，第一步尤其不可绕过。
    e.preventDefault();
    e.stopImmediatePropagation();
    return;
  }
  if (e.key === "Tab") {
    const dialog = $("#tourTooltip");
    if (!dialog) return;
    const focusables = $$('button:not([disabled]),[href],input:not([disabled]),select:not([disabled]),textarea:not([disabled]),[tabindex]:not([tabindex="-1"])', dialog).filter(el => el.offsetParent !== null);
    if (!focusables.length) { e.preventDefault(); try { dialog.focus(); } catch (_) {} return; }
    const first = focusables[0], last = focusables[focusables.length - 1];
    if (e.shiftKey && (document.activeElement === first || !dialog.contains(document.activeElement) || document.activeElement === dialog)) {
      e.preventDefault(); try { last.focus(); } catch (_) {}
    } else if (!e.shiftKey && (document.activeElement === last || !dialog.contains(document.activeElement) || document.activeElement === dialog)) {
      e.preventDefault(); try { first.focus(); } catch (_) {}
    }
  }
}, true);
window.addEventListener("resize", () => { if (onboardingTourIsActive()) onboardingTourPosition(); });
window.addEventListener("scroll", () => { if (onboardingTourIsActive()) onboardingTourPosition(); }, true);

/* ------------------------------ 启动 ------------------------------ */

function boot() {
  state.dismissedRemoteWarnings = loadRemoteWarningDismissals();
  notificationsUi = createNotificationsUi({
    $, esc, api, fmtTime,
    navigate: navigateNotificationAction,
  });
  notificationsUi.start();
  initHost();
  initRemoteUi();
  switchView("home", { initial: true });
  initOnboardingGuide(0);
  setInterval(pollTick, 3000);
  logPage.startPolling();
  setInterval(tickLiveDurations, 1000);
}

boot();
