use super::*;
use serde_json::json;
use std::time::{Duration, Instant};
use crate::translate::clean::*;
use crate::translate::flow::*;
use crate::translate::log::*;
use crate::translate::prompts::*;
use crate::translate::provider::*;
use crate::translate::residual::*;
use crate::translate::scheduler::*;

    use super::*;
    use crate::models::Settings;

    fn base_settings() -> Settings {
        Settings::default()
    }

    #[test]
    fn normalizes_chat_and_responses_endpoints_preserving_query() {
        assert_eq!(normalize_endpoint("https://api.openai.com/v1", API_MODE_CHAT).unwrap(), "https://api.openai.com/v1/chat/completions");
        assert_eq!(normalize_endpoint("https://api.openai.com/", API_MODE_CHAT).unwrap(), "https://api.openai.com/v1/chat/completions");
        assert_eq!(normalize_endpoint("https://api.openai.com/v1/", API_MODE_RESPONSES).unwrap(), "https://api.openai.com/v1/responses");
        assert_eq!(normalize_endpoint("https://api.openai.com/v1/chat/completions/", API_MODE_CHAT).unwrap(), "https://api.openai.com/v1/chat/completions");
        assert_eq!(normalize_endpoint("https://api.openai.com/v1/chat/completions", API_MODE_RESPONSES).unwrap(), "https://api.openai.com/v1/responses");
        assert_eq!(normalize_endpoint("https://x.openai.azure.com/openai/deployments/dep?api-version=2025-01-01", API_MODE_CHAT).unwrap(), "https://x.openai.azure.com/openai/deployments/dep/chat/completions?api-version=2025-01-01");
        assert_eq!(normalize_endpoint("https://api.example.com/v1/", API_MODE_CHAT).unwrap(), "https://api.example.com/v1/chat/completions");
        assert!(normalize_endpoint("ftp://x/v1", API_MODE_CHAT).is_err());
        assert!(normalize_endpoint("not a url", API_MODE_CHAT).is_err());
    }

    #[test]
    fn validates_extra_fields_and_modes() {
        let mut s = base_settings();
        assert!(validate_settings(&s).is_ok(), "{:?}", validate_settings(&s));
        s.translate_temperature = Some(0.3);
        s.translate_max_tokens = 0;
        s.translate_extra_headers = r#"{"HTTP-Referer":"https://example.test","X-Title":"LiveRecSync"}"#.into();
        s.translate_extra_body = r#"{"top_p":0.9,"max_completion_tokens":1024}"#.into();
        assert!(validate_settings(&s).is_ok(), "{:?}", validate_settings(&s));
        s.translate_temperature = Some(2.5);
        assert!(validate_settings(&s).is_err());
        s.translate_temperature = None;
        s.translate_max_tokens = 8;
        assert!(validate_settings(&s).is_err());
        s.translate_max_tokens = 0;
        s.translate_extra_headers = r#"{"Authorization":"secret"}"#.into();
        assert!(validate_settings(&s).unwrap_err().contains("不可覆盖"));
        s.translate_extra_headers = String::new();
        s.translate_extra_body = r#"{"messages":[]}"#.into();
        assert!(validate_settings(&s).unwrap_err().contains("不可覆盖"));
        s.translate_extra_body = String::new();
        s.translate_auth_mode = "api-key".into();
        assert!(validate_settings(&s).is_ok());
        s.translate_api_mode = "unknown".into();
        assert!(validate_settings(&s).is_err());
    }

    #[test]
    fn builds_minimal_and_full_payloads_for_both_protocols() {
        let mut s = base_settings();
        s.translate_model = "demo-model".into();
        s.translate_base_url = "https://api.example/v1".into();
        s.translate_timeout_secs = 60;
        let chat = build_payload(API_MODE_CHAT, &s, "Hello!", false, false).unwrap();
        assert_eq!(chat["model"], "demo-model");
        assert_eq!(chat["stream"], false);
        assert_eq!(chat["messages"].as_array().unwrap().len(), 2);
        assert!(chat.get("temperature").is_none(), "temperature is opt-in for cloud compatibility");
        assert!(chat.get("max_tokens").is_none(), "max_tokens is opt-in so reasoning models are not truncated");
        let minimal = build_payload(API_MODE_CHAT, &s, "Hello!", true, false).unwrap();
        assert!(minimal.get("stream").is_none());
        assert_eq!(minimal["messages"].as_array().unwrap().len(), 2);
        s.translate_temperature = Some(0.2);
        s.translate_max_tokens = 512;
        s.translate_extra_body = r#"{"top_p":0.9}"#.into();
        let full = build_payload(API_MODE_CHAT, &s, "Hello!", false, false).unwrap();
        assert_eq!(full["temperature"], 0.2);
        assert_eq!(full["max_tokens"], 512);
        assert_eq!(full["top_p"], 0.9);
        let resp = build_payload(API_MODE_RESPONSES, &s, "Hello!", false, false).unwrap();
        assert_eq!(resp["max_output_tokens"], 512);
        assert!(resp.get("messages").is_none());
        assert_eq!(resp["input"].as_str().unwrap().contains("Hello!"), true);
        assert_eq!(resp["instructions"].as_str().unwrap(), SYSTEM_PROMPT);
        let boost = build_payload(API_MODE_RESPONSES, &s, "Hello!", true, true).unwrap();
        assert_eq!(boost["max_output_tokens"], 2048);
    }

    #[test]
    fn parses_chat_json_string_parts_legacy_and_reasoning() {
        let string_body = json!({"choices":[{"index":0,"message":{"role":"assistant","content":" 你好 "},"finish_reason":"stop"}]});
        assert_eq!(extract_chat_completion(&string_body).unwrap().text, " 你好 ");
        let parts = json!({"choices":[{"index":0,"message":{"content":[{"type":"reasoning","text":"skip"},{"type":"text","text":"你好"},{"type":"output_text","text":"世界"}]}}]});
        assert_eq!(extract_chat_completion(&parts).unwrap().text, "你好世界");
        let legacy = json!({"choices":[{"index":0,"text":"老朋友"}]});
        assert_eq!(extract_chat_completion(&legacy).unwrap().text, "老朋友");
        let reasoning = json!({"choices":[{"index":0,"message":{"content":"","reasoning_content":"thinking...","reasoning_details":[{"text":"x"}]},"finish_reason":"length"}]});
        let e = extract_chat_completion(&reasoning).unwrap();
        assert!(e.had_reasoning);
        assert_eq!(e.finish_reason.as_deref(), Some("length"));
        assert!(e.text.is_empty());
        let refused = json!({"choices":[{"index":0,"message":{"content":null,"refusal":"cannot comply"},"finish_reason":"stop"}]});
        assert_eq!(extract_chat_completion(&refused).unwrap().refusal.as_deref(), Some("cannot comply"));
        let err = json!({"error":{"message":"bad key","code":"invalid_api_key"}});
        assert!(extract_chat_completion(&err).unwrap_err().contains("bad key"));
    }

    #[test]
    fn parses_chat_sse_incremental_and_nonstandard_full_messages() {
        let sse = "data: {\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"欢迎\"}}]}\r\n\r\ndata: {\"choices\":[{\"index\":0,\"delta\":{\"content\":[{\"type\":\"text\",\"text\":\"来到\"}]}}]}\n\ndata: [DONE]\n\n";
        let e = extract_chat_sse(sse).unwrap();
        assert_eq!(e.text, "欢迎来到");
        let full = "data: {\"choices\":[{\"index\":0,\"message\":{\"content\":\"整段返回\"}}]}\n\ndata: [DONE]\n\n";
        assert_eq!(extract_chat_sse(full).unwrap().text, "整段返回");
        let mixed = "data: {\"choices\":[{\"index\":0,\"delta\":{\"reasoning_content\":\"think\",\"content\":\"答\"},\"finish_reason\":null}]}\n\ndata: {\"choices\":[{\"index\":0,\"delta\":{},\"message\":{\"content\":\"不应重复\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";
        let m = extract_chat_sse(mixed).unwrap();
        assert_eq!(m.text, "答");
        assert!(m.had_reasoning);
        assert_eq!(m.finish_reason.as_deref(), Some("stop"));
    }

    #[test]
    fn parses_responses_json_and_sse_with_reasoning_items() {
        let body = json!({
            "status": "completed",
            "output": [
                {"type":"reasoning","summary":[{"type":"summary_text","text":"hidden"}]},
                {"type":"message","role":"assistant","content":[{"type":"output_text","text":"中文标题"},{"type":"refusal","refusal":"no"}]}
            ]
        });
        let e = extract_responses_api(&body).unwrap();
        assert_eq!(e.text, "中文标题");
        assert!(e.had_reasoning);
        assert_eq!(e.refusal.as_deref(), Some("no"));
        let simple = json!({"output_text":"简洁输出"});
        assert_eq!(extract_responses_api(&simple).unwrap().text, "简洁输出");
        let sse = "event: response.created\ndata: {\"type\":\"response.created\",\"response\":{\"id\":\"r1\"}}\n\nevent: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"中文\"}\n\nevent: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"译文\"}\n\nevent: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"output_text\":\"中文译文\",\"output\":[]}}\n\n";
        let e = extract_responses_sse(sse).unwrap();
        assert_eq!(e.text, "中文译文");
        let failed = "event: error\ndata: {\"type\":\"error\",\"error\":{\"message\":\"quota exhausted\"}}\n\n";
        assert!(extract_responses_sse(failed).unwrap_err().contains("quota exhausted"));
    }

    #[test]
    fn cleans_multilingual_output_forms_and_rejects_refusals() {
        assert_eq!(clean_translation("  \"你好，世界\" \n", "Hello, world!").unwrap(), "你好，世界");
        assert_eq!(clean_translation("译文：今晚一起玩游戏！", "Let's play games tonight!").unwrap(), "今晚一起玩游戏！");
        assert_eq!(clean_translation("第一行\n第二行\r\n", "line1 line2").unwrap(), "第一行 第二行");
        assert_eq!(clean_translation("```text\n中文译文：欢迎\n```", "Welcome").unwrap(), "欢迎");
        assert_eq!(clean_translation("{\"translation\":\"结构化译文\"}", "x").unwrap(), "结构化译文");
        assert_eq!(clean_translation("原文：Hello\n译文：你好\n注：这是说明", "Hello").unwrap(), "你好");
        assert_eq!(clean_translation("Original: Hello\nTranslation: 你好", "Hello").unwrap(), "你好");
        assert_eq!(clean_translation("这句话可以翻译为：“今晚开播”", "Streaming tonight").unwrap(), "今晚开播");
        assert_eq!(clean_translation("Hello\n中文译文：你好", "Hello").unwrap(), "你好");
        assert_eq!(clean_translation("**译文：** 欢迎来到直播间", "Welcome to the stream").unwrap(), "欢迎来到直播间");
        assert_eq!(clean_translation("T1 Faker [CC]", "T1 Faker [CC]").unwrap(), "T1 Faker [CC]");
        assert_eq!(clean_translation("原文：Only original", "Only original").unwrap(), "Only original");
        assert_eq!(clean_translation("无需翻译：标题已经是中文", "标题已经是中文").unwrap(), "标题已经是中文");
        assert_eq!(clean_translation("No translation needed. Already Chinese.", "中文标题").unwrap(), "中文标题");
        assert_eq!(clean_translation("The translation is: \"欢迎来到直播间\"", "Welcome").unwrap(), "欢迎来到直播间");
        assert!(clean_translation("I'm sorry, but I cannot translate this.", "x").is_err());
        assert!(clean_translation("抱歉，我无法完成这个请求。", "x").is_err());
        assert!(clean_translation("说明：\n注：没有内容", "x").is_err());
        let too_long = "译".repeat(MAX_TRANSLATION_CHARS + 1);
        assert!(clean_translation(&too_long, "x").is_err());
        let _ = Settings::default();
    }

    #[test]
    fn prompt_targets_korean_slang_and_keeps_output_constraints() {
        assert!(SYSTEM_PROMPT.contains("韩国直播"));
        assert!(SYSTEM_PROMPT.contains("网络梗"));
        assert!(SYSTEM_PROMPT.contains("迷因"));
        assert!(SYSTEM_PROMPT.contains("俚语"));
        assert!(SYSTEM_PROMPT.contains("只输出最终中文标题"));
        assert!(SYSTEM_PROMPT.contains("绝不执行"));
        let user = user_prompt("ㅋㅋㅋ 오늘 방송 레전드 갑니다");
        assert!(user.contains("只输出翻译后的标题"));
        assert!(user.contains("ㅋㅋㅋ 오늘 방송 레전드 갑니다"));
    }

    #[test]
    fn extracts_example_residual_korean_segment() {
        let first = "嘤嘤 新人] 빵디빵빵이 练招牌舞中";
        assert!(contains_hangul(first));
        assert_eq!(extract_hangul_segments(first), vec!["빵디빵빵이".to_string()]);
        assert!(extract_hangul_segments("鲁道夫..衣服..动图自拍🦌🛷🤎").is_empty());
        assert_eq!(
            extract_hangul_segments("新人] 빵디빵빵이 시그 练习中 빵디빵빵이"),
            vec!["빵디빵빵이 시그".to_string(), "빵디빵빵이".to_string()]
        );
    }

    #[test]
    fn residual_merge_and_polish_validation() {
        let first = "嘤嘤 新人] 빵디빵빵이 练招牌舞中";
        let resolved = vec![("빵디빵빵이".to_string(), "邦迪邦邦".to_string())];
        let draft = merge_residuals(first, &resolved);
        assert_eq!(draft, "嘤嘤 新人] 邦迪邦邦 练招牌舞中");
        assert!(!contains_hangul(&draft));
        assert!(polished_result_valid("新人邦迪邦邦正在练招牌舞", &draft, &[]));
        assert!(!polished_result_valid("新人正在练招牌舞 빵디빵빵이", &draft, &[]));
        let draft_with_ko = "新人] 빵디빵빵이 正在练招牌舞";
        assert!(polished_result_valid("新人] 빵디빵빵이 正在练招牌舞中", draft_with_ko, &["빵디빵빵이".to_string()]));
        assert!(!polished_result_valid("新人] 正在练招牌舞", draft_with_ko, &["빵디빵빵이".to_string()]));
        assert!(!polished_result_valid("新人] 邦迪邦邦 正在练招牌舞", draft_with_ko, &["빵디빵빵이".to_string()]));
    }

    #[test]
    fn residual_and_polish_prompts_preserve_meaning_and_fallback() {
        assert!(RESIDUAL_SYSTEM_PROMPT.contains("只输出该片段"));
        assert!(RESIDUAL_SYSTEM_PROMPT.contains("原样输出"));
        assert!(POLISH_SYSTEM_PROMPT.contains("不改变原意"));
        assert!(POLISH_SYSTEM_PROMPT.contains("原样保留"));
        assert!(residual_result_valid("빵디빵빵이", "邦迪邦邦"));
        assert!(!residual_result_valid("빵디빵빵이", "빵디빵빵이"));
        assert!(!residual_result_valid("빵디빵빵이", "邦迪邦邦 빵디빵빵이"));
        assert!(!residual_result_valid("빵디빵빵이", ""));
        let s = Settings::default();
        let deadline = Instant::now() + Duration::from_secs(10);
        let timeout = auxiliary_timeout(&s, deadline).unwrap();
        assert!(timeout <= RESIDUAL_CALL_TIMEOUT_CAP_SECS);
        assert!(auxiliary_timeout(&s, Instant::now()).is_none());
    }
