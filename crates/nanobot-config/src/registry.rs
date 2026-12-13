//! The provider registry: metadata for every LLM backend nanobot knows about.
//!
//! This mirrors upstream `nanobot/providers/registry.py`. Each [`ProviderSpec`]
//! carries the static facts routing needs — which model-name keywords select it,
//! whether it is local, whether it authenticates via OAuth — so that
//! [`crate::schema::Config::match_provider`] can pick a backend from a bare model
//! string without consulting the network.
//!
//! Routing is data-driven on purpose. Adding a provider should mean adding one
//! entry here, not editing the matching algorithm.

/// Static metadata about one LLM backend.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProviderSpec {
    /// Config key under `providers.<name>`, and the canonical registry name.
    pub name: &'static str,
    /// Human-readable name for `nanobot status` and diagnostics.
    pub label: &'static str,
    /// Substrings that, when found in a lowercased model string, select this
    /// provider. Matched with `kw in model or kw in model_with_underscores`, so
    /// `gpt-4` also matches the keyword `gpt_4`.
    pub keywords: &'static [&'static str],
    /// Default base URL when the config does not set `apiBase`.
    pub default_api_base: Option<&'static str>,
    /// Runs on the operator's own machine (Ollama, vLLM, LM Studio, …).
    ///
    /// Local providers are gated harder than remote ones during keyword
    /// matching: see the foreign-prefix rule in [`crate::schema::Config::match_provider`].
    pub is_local: bool,
    /// Authenticates through an interactive OAuth flow rather than an API key.
    ///
    /// OAuth providers are never selected by fallback, because they require an
    /// explicit model choice.
    pub is_oauth: bool,
    /// Authenticates with a key the user pastes directly, with no special flow.
    pub is_direct: bool,
    /// Used only for audio transcription, not for chat turns.
    ///
    /// Skipped entirely by model matching.
    pub is_transcription_only: bool,
    /// A string that, when present in a configured `apiBase`, identifies this
    /// provider (e.g. Ollama matches `11434`). Preferred over registry order when
    /// several local providers are configured.
    pub detect_by_base_keyword: Option<&'static str>,
}

impl ProviderSpec {
    /// Whether this provider can serve chat turns.
    pub fn serves_chat(&self) -> bool {
        !self.is_transcription_only
    }

    /// Whether this provider is eligible as a last-resort fallback.
    ///
    /// OAuth and transcription-only providers are excluded: OAuth needs an
    /// explicit model, and a transcription endpoint cannot answer a chat turn.
    pub fn is_fallback_eligible(&self) -> bool {
        !self.is_oauth && !self.is_transcription_only
    }
}

/// Every known provider, in match order.
///
/// Order is significant. Keyword matching walks this list front to back and takes
/// the first configured match, so a more specific provider must precede a more
/// general one.
pub static PROVIDERS: &[ProviderSpec] = &[
    // `custom` is the user's own OpenAI-compatible endpoint. It carries no
    // keywords, so it is only ever selected by explicit name or as the final
    // fallback — which is why `openai` resolves to the same config slot.
    ProviderSpec {
        name: "custom",
        label: "Custom (OpenAI-compatible)",
        keywords: &[],
        default_api_base: None,
        is_local: false,
        is_oauth: false,
        is_direct: true,
        is_transcription_only: false,
        detect_by_base_keyword: None,
    },
    ProviderSpec {
        name: "anthropic",
        label: "Anthropic",
        keywords: &["claude", "anthropic"],
        default_api_base: Some("https://api.anthropic.com"),
        is_local: false,
        is_oauth: false,
        is_direct: false,
        is_transcription_only: false,
        detect_by_base_keyword: None,
    },
    ProviderSpec {
        name: "openai",
        label: "OpenAI",
        keywords: &["gpt-", "o1", "o3", "o4", "openai", "chatgpt"],
        default_api_base: Some("https://api.openai.com/v1"),
        is_local: false,
        is_oauth: false,
        is_direct: false,
        is_transcription_only: false,
        detect_by_base_keyword: None,
    },
    ProviderSpec {
        name: "openrouter",
        label: "OpenRouter",
        keywords: &["openrouter"],
        default_api_base: Some("https://openrouter.ai/api/v1"),
        is_local: false,
        is_oauth: false,
        is_direct: false,
        is_transcription_only: false,
        detect_by_base_keyword: None,
    },
    ProviderSpec {
        name: "azure_openai",
        label: "Azure OpenAI",
        keywords: &["azure"],
        default_api_base: None,
        is_local: false,
        is_oauth: false,
        is_direct: false,
        is_transcription_only: false,
        detect_by_base_keyword: None,
    },
    ProviderSpec {
        name: "bedrock",
        label: "AWS Bedrock",
        keywords: &["bedrock", "converse"],
        default_api_base: None,
        is_local: false,
        is_oauth: false,
        is_direct: false,
        is_transcription_only: false,
        detect_by_base_keyword: None,
    },
    ProviderSpec {
        name: "deepseek",
        label: "DeepSeek",
        keywords: &["deepseek"],
        default_api_base: Some("https://api.deepseek.com"),
        is_local: false,
        is_oauth: false,
        is_direct: false,
        is_transcription_only: false,
        detect_by_base_keyword: None,
    },
    ProviderSpec {
        name: "gemini",
        label: "Google Gemini",
        keywords: &["gemini", "google"],
        default_api_base: Some("https://generativelanguage.googleapis.com/v1beta/openai"),
        is_local: false,
        is_oauth: false,
        is_direct: false,
        is_transcription_only: false,
        detect_by_base_keyword: None,
    },
    ProviderSpec {
        name: "moonshot",
        label: "Moonshot",
        keywords: &["moonshot", "kimi"],
        default_api_base: Some("https://api.moonshot.cn/v1"),
        is_local: false,
        is_oauth: false,
        is_direct: false,
        is_transcription_only: false,
        detect_by_base_keyword: None,
    },
    ProviderSpec {
        name: "kimi_coding",
        label: "Kimi Coding Plan",
        keywords: &["kimi-coding"],
        default_api_base: None,
        is_local: false,
        is_oauth: false,
        is_direct: false,
        is_transcription_only: false,
        detect_by_base_keyword: None,
    },
    ProviderSpec {
        name: "groq",
        label: "Groq",
        keywords: &["groq", "llama-3.1", "llama-3.3"],
        default_api_base: Some("https://api.groq.com/openai/v1"),
        is_local: false,
        is_oauth: false,
        is_direct: false,
        is_transcription_only: false,
        detect_by_base_keyword: None,
    },
    ProviderSpec {
        name: "mistral",
        label: "Mistral",
        keywords: &["mistral", "mixtral", "magistral", "codestral"],
        default_api_base: Some("https://api.mistral.ai/v1"),
        is_local: false,
        is_oauth: false,
        is_direct: false,
        is_transcription_only: false,
        detect_by_base_keyword: None,
    },
    ProviderSpec {
        name: "minimax",
        label: "minimax",
        keywords: &["minimax"],
        default_api_base: Some("https://api.minimax.io/v1"),
        is_local: false,
        is_oauth: false,
        is_direct: false,
        is_transcription_only: false,
        detect_by_base_keyword: None,
    },
    ProviderSpec {
        name: "minimax_anthropic",
        label: "minimax (Anthropic)",
        keywords: &["minimax-anthropic"],
        default_api_base: None,
        is_local: false,
        is_oauth: false,
        is_direct: false,
        is_transcription_only: false,
        detect_by_base_keyword: None,
    },
    ProviderSpec {
        name: "zhipu",
        label: "Zhipu",
        keywords: &["glm-", "zhipu", "chatglm"],
        default_api_base: Some("https://open.bigmodel.cn/api/paas/v4"),
        is_local: false,
        is_oauth: false,
        is_direct: false,
        is_transcription_only: false,
        detect_by_base_keyword: None,
    },
    ProviderSpec {
        name: "dashscope",
        label: "DashScope",
        keywords: &["qwen", "dashscope"],
        default_api_base: Some("https://dashscope.aliyuncs.com/compatible-mode/v1"),
        is_local: false,
        is_oauth: false,
        is_direct: false,
        is_transcription_only: false,
        detect_by_base_keyword: None,
    },
    ProviderSpec {
        name: "modelscope",
        label: "ModelScope",
        keywords: &["modelscope"],
        default_api_base: Some("https://api-inference.modelscope.cn/v1"),
        is_local: false,
        is_oauth: false,
        is_direct: false,
        is_transcription_only: false,
        detect_by_base_keyword: None,
    },
    ProviderSpec {
        name: "qianfan",
        label: "Qianfan",
        keywords: &["qianfan", "ernie"],
        default_api_base: Some("https://qianfan.baidubce.com/v2"),
        is_local: false,
        is_oauth: false,
        is_direct: false,
        is_transcription_only: false,
        detect_by_base_keyword: None,
    },
    ProviderSpec {
        name: "nvidia",
        label: "NVIDIA NIM",
        keywords: &["nvidia", "nemotron", "nvidia/"],
        default_api_base: Some("https://integrate.api.nvidia.com/v1"),
        is_local: false,
        is_oauth: false,
        is_direct: false,
        is_transcription_only: false,
        detect_by_base_keyword: None,
    },
    ProviderSpec {
        name: "huggingface",
        label: "HuggingFace",
        keywords: &["huggingface", "hf.co"],
        default_api_base: Some("https://router.huggingface.co/v1"),
        is_local: false,
        is_oauth: false,
        is_direct: false,
        is_transcription_only: false,
        detect_by_base_keyword: None,
    },
    ProviderSpec {
        name: "siliconflow",
        label: "SiliconFlow",
        keywords: &["siliconflow"],
        default_api_base: Some("https://api.siliconflow.cn/v1"),
        is_local: false,
        is_oauth: false,
        is_direct: false,
        is_transcription_only: false,
        detect_by_base_keyword: None,
    },
    ProviderSpec {
        name: "volcengine",
        label: "VolcEngine",
        keywords: &["volcengine", "doubao"],
        default_api_base: Some("https://ark.cn-beijing.volces.com/api/v3"),
        is_local: false,
        is_oauth: false,
        is_direct: false,
        is_transcription_only: false,
        detect_by_base_keyword: None,
    },
    ProviderSpec {
        name: "volcengine_coding_plan",
        label: "VolcEngine Coding Plan",
        keywords: &["volcengine-coding"],
        default_api_base: None,
        is_local: false,
        is_oauth: false,
        is_direct: false,
        is_transcription_only: false,
        detect_by_base_keyword: None,
    },
    ProviderSpec {
        name: "byteplus",
        label: "BytePlus",
        keywords: &["byteplus"],
        default_api_base: Some("https://ark.ap-southeast.bytepluses.com/api/v3"),
        is_local: false,
        is_oauth: false,
        is_direct: false,
        is_transcription_only: false,
        detect_by_base_keyword: None,
    },
    ProviderSpec {
        name: "byteplus_coding_plan",
        label: "BytePlus Coding Plan",
        keywords: &["byteplus-coding"],
        default_api_base: None,
        is_local: false,
        is_oauth: false,
        is_direct: false,
        is_transcription_only: false,
        detect_by_base_keyword: None,
    },
    ProviderSpec {
        name: "novita",
        label: "Novita",
        keywords: &["novita"],
        default_api_base: Some("https://api.novita.ai/v3/openai"),
        is_local: false,
        is_oauth: false,
        is_direct: false,
        is_transcription_only: false,
        detect_by_base_keyword: None,
    },
    ProviderSpec {
        name: "edenai",
        label: "Eden AI",
        keywords: &["edenai", "eden-ai"],
        default_api_base: Some("https://api.edenai.run/v2"),
        is_local: false,
        is_oauth: false,
        is_direct: false,
        is_transcription_only: false,
        detect_by_base_keyword: None,
    },
    ProviderSpec {
        name: "aihubmix",
        label: "AiHubMix",
        keywords: &["aihubmix"],
        default_api_base: Some("https://aihubmix.com/v1"),
        is_local: false,
        is_oauth: false,
        is_direct: false,
        is_transcription_only: false,
        detect_by_base_keyword: None,
    },
    ProviderSpec {
        name: "orcarouter",
        label: "OrcaRouter",
        keywords: &["orcarouter"],
        default_api_base: Some("https://api.orcarouter.ai/v1"),
        is_local: false,
        is_oauth: false,
        is_direct: false,
        is_transcription_only: false,
        detect_by_base_keyword: None,
    },
    ProviderSpec {
        name: "skywork",
        label: "Skywork",
        keywords: &["skywork", "apifree"],
        default_api_base: Some("https://api.skywork.ai/v1"),
        is_local: false,
        is_oauth: false,
        is_direct: false,
        is_transcription_only: false,
        detect_by_base_keyword: None,
    },
    ProviderSpec {
        name: "stepfun",
        label: "StepFun",
        keywords: &["stepfun", "step-"],
        default_api_base: Some("https://api.stepfun.com/v1"),
        is_local: false,
        is_oauth: false,
        is_direct: false,
        is_transcription_only: false,
        detect_by_base_keyword: None,
    },
    ProviderSpec {
        name: "xiaomi_mimo",
        label: "Xiaomi MIMO",
        keywords: &["mimo", "xiaomi"],
        default_api_base: Some("https://api.xiaomimimo.com/v1"),
        is_local: false,
        is_oauth: false,
        is_direct: false,
        is_transcription_only: false,
        detect_by_base_keyword: None,
    },
    ProviderSpec {
        name: "longcat",
        label: "LongCat",
        keywords: &["longcat"],
        default_api_base: Some("https://api.longcat.chat/openai/v1"),
        is_local: false,
        is_oauth: false,
        is_direct: false,
        is_transcription_only: false,
        detect_by_base_keyword: None,
    },
    ProviderSpec {
        name: "ant_ling",
        label: "Ant Ling",
        keywords: &["antling", "ant-ling"],
        default_api_base: Some("https://api.antling.ai/v1"),
        is_local: false,
        is_oauth: false,
        is_direct: false,
        is_transcription_only: false,
        detect_by_base_keyword: None,
    },
    ProviderSpec {
        name: "opencode_zen",
        label: "OpenCode Zen",
        keywords: &["opencode-zen", "zen/"],
        default_api_base: None,
        is_local: false,
        is_oauth: false,
        is_direct: false,
        is_transcription_only: false,
        detect_by_base_keyword: None,
    },
    ProviderSpec {
        name: "opencode_go",
        label: "OpenCode Go",
        keywords: &["opencode-go"],
        default_api_base: None,
        is_local: false,
        is_oauth: false,
        is_direct: false,
        is_transcription_only: false,
        detect_by_base_keyword: None,
    },
    // Local providers. Ordered so the most commonly used come first, but see
    // `detect_by_base_keyword` which overrides order when several are configured.
    ProviderSpec {
        name: "ollama",
        label: "Ollama",
        keywords: &["llama", "mistral-nemo", "qwen2", "gemma"],
        default_api_base: Some("http://localhost:11434/v1"),
        is_local: true,
        is_oauth: false,
        is_direct: false,
        is_transcription_only: false,
        detect_by_base_keyword: Some("11434"),
    },
    ProviderSpec {
        name: "lm_studio",
        label: "LM Studio",
        keywords: &["lmstudio", "lm-studio"],
        default_api_base: Some("http://localhost:1234/v1"),
        is_local: true,
        is_oauth: false,
        is_direct: false,
        is_transcription_only: false,
        detect_by_base_keyword: Some("1234"),
    },
    ProviderSpec {
        name: "vllm",
        label: "vLLM",
        keywords: &["vllm"],
        default_api_base: Some("http://localhost:8000/v1"),
        is_local: true,
        is_oauth: false,
        is_direct: false,
        is_transcription_only: false,
        detect_by_base_keyword: Some("8000"),
    },
    ProviderSpec {
        name: "atomic_chat",
        label: "Atomic Chat",
        keywords: &["atomic-chat", "atomic_chat"],
        default_api_base: Some("http://localhost:8080/v1"),
        is_local: true,
        is_oauth: false,
        is_direct: false,
        is_transcription_only: false,
        detect_by_base_keyword: None,
    },
    ProviderSpec {
        name: "ovms",
        label: "OpenVINO Model Server",
        keywords: &["ovms", "openvino"],
        default_api_base: Some("http://localhost:9000/v1"),
        is_local: true,
        is_oauth: false,
        is_direct: false,
        is_transcription_only: false,
        detect_by_base_keyword: Some("9000"),
    },
    // OAuth providers. Only ever selected when the user names them explicitly.
    ProviderSpec {
        name: "openai_codex",
        label: "OpenAI Codex (OAuth)",
        keywords: &["codex"],
        default_api_base: None,
        is_local: false,
        is_oauth: true,
        is_direct: false,
        is_transcription_only: false,
        detect_by_base_keyword: None,
    },
    ProviderSpec {
        name: "xai_grok",
        label: "xAI Grok (OAuth)",
        keywords: &["grok"],
        default_api_base: None,
        is_local: false,
        is_oauth: true,
        is_direct: false,
        is_transcription_only: false,
        detect_by_base_keyword: None,
    },
    ProviderSpec {
        name: "github_copilot",
        label: "GitHub Copilot (OAuth)",
        keywords: &["copilot"],
        default_api_base: None,
        is_local: false,
        is_oauth: true,
        is_direct: false,
        is_transcription_only: false,
        detect_by_base_keyword: None,
    },
    // Transcription-only. Never matched for chat turns.
    ProviderSpec {
        name: "assemblyai",
        label: "AssemblyAI",
        keywords: &["assemblyai"],
        default_api_base: Some("https://api.assemblyai.com/v2"),
        is_local: false,
        is_oauth: false,
        is_direct: false,
        is_transcription_only: true,
        detect_by_base_keyword: None,
    },
];

/// Finds a provider spec by exact registry name.
///
/// Matching is case-insensitive and treats `-` and `_` as equivalent, so a
/// config key of `azure-openai` resolves to the `azure_openai` spec.
pub fn find_by_name(name: &str) -> Option<&'static ProviderSpec> {
    let needle = normalize(name);
    PROVIDERS.iter().find(|spec| normalize(spec.name) == needle)
}

/// The environment variable each provider's key is expected in.
///
/// Separate from [`PROVIDERS`] because it is only needed where a key is
/// *asked for*: onboarding, and the error message when one is missing. A
/// provider with no entry here is configured with `apiBase` instead — the
/// local ones — or through OAuth.
const ENV_VARS: &[(&str, &str)] = &[
    ("anthropic", "ANTHROPIC_API_KEY"),
    ("openai", "OPENAI_API_KEY"),
    ("openrouter", "OPENROUTER_API_KEY"),
    ("azure_openai", "AZURE_OPENAI_API_KEY"),
    ("deepseek", "DEEPSEEK_API_KEY"),
    ("gemini", "GEMINI_API_KEY"),
    ("moonshot", "MOONSHOT_API_KEY"),
    ("kimi_coding", "KIMI_API_KEY"),
    ("groq", "GROQ_API_KEY"),
    ("mistral", "MISTRAL_API_KEY"),
    ("minimax", "MINIMAX_API_KEY"),
    ("minimax_anthropic", "MINIMAX_API_KEY"),
    ("zhipu", "ZHIPU_API_KEY"),
    ("dashscope", "DASHSCOPE_API_KEY"),
    ("modelscope", "MODELSCOPE_API_KEY"),
    ("qianfan", "QIANFAN_API_KEY"),
    ("nvidia", "NVIDIA_API_KEY"),
    ("huggingface", "HF_TOKEN"),
    ("siliconflow", "SILICONFLOW_API_KEY"),
    ("volcengine", "VOLCENGINE_API_KEY"),
    ("volcengine_coding_plan", "VOLCENGINE_API_KEY"),
    ("byteplus", "BYTEPLUS_API_KEY"),
    ("byteplus_coding_plan", "BYTEPLUS_API_KEY"),
    ("novita", "NOVITA_API_KEY"),
    ("edenai", "EDENAI_API_KEY"),
    ("aihubmix", "AIHUBMIX_API_KEY"),
    ("orcarouter", "ORCAROUTER_API_KEY"),
    ("skywork", "SKYWORK_API_KEY"),
    ("stepfun", "STEPFUN_API_KEY"),
    ("xiaomi_mimo", "XIAOMI_MIMO_API_KEY"),
    ("longcat", "LONGCAT_API_KEY"),
    ("ant_ling", "ANT_LING_API_KEY"),
    ("opencode_zen", "OPENCODE_API_KEY"),
    ("opencode_go", "OPENCODE_API_KEY"),
];

/// The environment variable a provider's key is expected in.
///
/// `None` for the providers that authenticate some other way: the local ones
/// use `apiBase`, the OAuth ones use a login flow, and `custom` is whatever
/// the user says it is.
pub fn env_var_for(name: &str) -> Option<&'static str> {
    let needle = normalize(name);
    ENV_VARS
        .iter()
        .find(|(provider, _)| normalize(provider) == needle)
        .map(|(_, variable)| *variable)
}

/// The model a provider is used with when the user has not chosen one.
///
/// Deliberately a model each provider is known to serve, rather than the
/// newest one: a default that the provider has retired is a default that
/// fails on the first turn.
const DEFAULT_MODELS: &[(&str, &str)] = &[
    ("anthropic", "anthropic/claude-opus-4-5"),
    ("openai", "openai/gpt-4o"),
    ("openrouter", "openrouter/anthropic/claude-sonnet-4"),
    ("azure_openai", "azure_openai/gpt-4o"),
    ("deepseek", "deepseek/deepseek-chat"),
    ("gemini", "gemini/gemini-2.0-flash"),
    ("moonshot", "moonshot/moonshot-v1-8k"),
    ("kimi_coding", "kimi_coding/kimi-k2"),
    ("groq", "groq/llama-3.3-70b-versatile"),
    ("mistral", "mistral/mistral-large-latest"),
    ("minimax", "minimax/minimax-m2"),
    ("minimax_anthropic", "minimax_anthropic/minimax-m2"),
    ("zhipu", "zhipu/glm-4.6"),
    ("dashscope", "dashscope/qwen-max"),
    ("modelscope", "modelscope/qwen-max"),
    ("qianfan", "qianfan/ernie-4.5-turbo-128k"),
    ("nvidia", "nvidia/nemotron-3-nano-omni-30b-a3b-reasoning"),
    (
        "huggingface",
        "huggingface/meta-llama/Llama-3.3-70B-Instruct",
    ),
    ("siliconflow", "siliconflow/deepseek-ai/DeepSeek-V3"),
    ("volcengine", "volcengine/doubao-seed-1-6"),
    (
        "volcengine_coding_plan",
        "volcengine_coding_plan/doubao-seed-1-6",
    ),
    ("byteplus", "byteplus/doubao-seed-1-6"),
    (
        "byteplus_coding_plan",
        "byteplus_coding_plan/doubao-seed-1-6",
    ),
    ("novita", "novita/deepseek/deepseek-v3-0324"),
    ("edenai", "edenai/openai/gpt-4o"),
    ("aihubmix", "aihubmix/openai/gpt-4o"),
    ("orcarouter", "orcarouter/openai/gpt-4o"),
    ("skywork", "skywork/skywork-llama-3-70b"),
    ("stepfun", "stepfun/step-3-32b"),
    ("xiaomi_mimo", "xiaomi_mimo/mimo-v2-flash"),
    ("longcat", "longcat/longcat-flash-chat"),
    ("ant_ling", "ant_ling/glm-4.5"),
    ("opencode_zen", "opencode_zen/grok-code"),
    ("opencode_go", "opencode_go/grok-code"),
];

/// The model a provider is used with when the user has not chosen one.
pub fn default_model_for(name: &str) -> Option<&'static str> {
    let needle = normalize(name);
    DEFAULT_MODELS
        .iter()
        .find(|(provider, _)| normalize(provider) == needle)
        .map(|(_, model)| *model)
}

/// Finds the first spec whose keywords appear in `model`.
///
/// Used by diagnostics and tests; the real routing path needs the configured-key
/// gating in [`crate::schema::Config::match_provider`], so prefer that.
pub fn find_by_model(model: &str) -> Option<&'static ProviderSpec> {
    let lower = model.to_lowercase();
    let underscored = lower.replace('-', "_");
    PROVIDERS.iter().find(|spec| {
        spec.serves_chat()
            && spec.keywords.iter().any(|kw| {
                // Compare both spellings: a keyword written `glm-` must also
                // match `glm_4`, and a keyword written `o1` must match `o1-mini`.
                let kw_underscored = kw.replace('-', "_");
                lower.contains(*kw)
                    || underscored.contains(kw)
                    || underscored.contains(&kw_underscored)
            })
    })
}

/// Whether `host` refers to the local machine.
///
/// Binds to a non-loopback host expose the agent beyond this machine, which
/// gates an API key requirement and a WebUI confirmation.
pub fn is_loopback_host(host: &str) -> bool {
    let mut authority = host.trim();
    // Strip a URL prefix and any path, leaving the host[:port].
    for prefix in ["http://", "https://"] {
        if let Some(rest) = authority.strip_prefix(prefix) {
            authority = rest;
            break;
        }
    }
    let authority = match authority.split_once('/') {
        Some((before, _)) => before,
        None => authority,
    };

    // A bracketed IPv6 literal (`[::1]:8765`) must be unwrapped before the port
    // is split off, or `::1` would be read as the host `:`.
    if let Some(rest) = authority.strip_prefix('[') {
        let host_part = rest.split(']').next().unwrap_or("");
        return host_part == "::1";
    }

    // A bare IPv6 address contains several colons, while `host:port` contains
    // exactly one. Counting distinguishes the two without a full parser.
    let colons = authority.matches(':').count();
    if colons > 1 {
        return authority == "::1";
    }

    let host = authority.split(':').next().unwrap_or(authority);
    host == "localhost" || host.starts_with("127.")
}

fn normalize(name: &str) -> String {
    name.to_lowercase().replace('-', "_")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registry_contains_forty_five_specs() {
        assert_eq!(
            PROVIDERS.len(),
            45,
            "PLAN.md §7 fixes the registry at 45 entries"
        );
    }

    #[test]
    fn registry_includes_every_provider_named_in_the_plan() {
        // Guards against a provider being dropped from the table during an edit.
        for name in [
            "custom",
            "anthropic",
            "openai",
            "openrouter",
            "azure_openai",
            "bedrock",
            "deepseek",
            "gemini",
            "moonshot",
            "kimi_coding",
            "groq",
            "mistral",
            "minimax",
            "minimax_anthropic",
            "zhipu",
            "dashscope",
            "modelscope",
            "qianfan",
            "nvidia",
            "huggingface",
            "siliconflow",
            "volcengine",
            "volcengine_coding_plan",
            "byteplus",
            "byteplus_coding_plan",
            "novita",
            "edenai",
            "aihubmix",
            "orcarouter",
            "skywork",
            "stepfun",
            "xiaomi_mimo",
            "longcat",
            "ant_ling",
            "opencode_zen",
            "opencode_go",
            "ollama",
            "lm_studio",
            "vllm",
            "atomic_chat",
            "ovms",
            "openai_codex",
            "xai_grok",
            "github_copilot",
            "assemblyai",
        ] {
            assert!(
                find_by_name(name).is_some(),
                "PLAN.md §7 names `{name}` but the registry lacks it"
            );
        }
    }

    #[test]
    fn registry_names_are_unique() {
        let mut names: Vec<&str> = PROVIDERS.iter().map(|s| s.name).collect();
        let before = names.len();
        names.sort_unstable();
        names.dedup();
        assert_eq!(names.len(), before, "duplicate provider name in PROVIDERS");
    }

    #[test]
    fn find_by_name_normalizes_dashes_and_case() {
        assert_eq!(
            find_by_name("azure_openai").map(|s| s.name),
            Some("azure_openai")
        );
        assert_eq!(
            find_by_name("azure-openai").map(|s| s.name),
            Some("azure_openai")
        );
        assert_eq!(
            find_by_name("AZURE_OPENAI").map(|s| s.name),
            Some("azure_openai")
        );
    }

    #[test]
    fn find_by_name_returns_none_for_unknown() {
        assert!(find_by_name("not_a_provider").is_none());
    }

    #[test]
    fn find_by_model_matches_keywords_case_insensitively() {
        assert_eq!(
            find_by_model("claude-opus-4-5").map(|s| s.name),
            Some("anthropic")
        );
        assert_eq!(find_by_model("gpt-4o").map(|s| s.name), Some("openai"));
        assert_eq!(
            find_by_model("deepseek-chat").map(|s| s.name),
            Some("deepseek")
        );
    }

    #[test]
    fn find_by_model_skips_transcription_only_providers() {
        // assemblyai has keywords but must never be chosen for a chat turn.
        assert_ne!(
            find_by_model("assemblyai").map(|s| s.name),
            Some("assemblyai")
        );
    }

    #[test]
    fn find_by_model_matches_underscored_variants() {
        // A keyword containing `-` also matches a model spelled with `_`, because
        // model ids are written both ways across providers.
        assert_eq!(find_by_model("glm-4").map(|s| s.name), Some("zhipu"));
        assert_eq!(find_by_model("glm_4").map(|s| s.name), Some("zhipu"));
    }

    #[test]
    fn transcription_provider_is_excluded_from_fallback() {
        let spec = find_by_name("assemblyai").unwrap();
        assert!(!spec.serves_chat());
        assert!(!spec.is_fallback_eligible());
    }

    #[test]
    fn oauth_providers_are_excluded_from_fallback() {
        for name in ["openai_codex", "xai_grok", "github_copilot"] {
            let spec = find_by_name(name).unwrap();
            assert!(spec.is_oauth, "{name} should be OAuth");
            assert!(
                !spec.is_fallback_eligible(),
                "{name} must not be a fallback"
            );
        }
    }

    #[test]
    fn local_providers_carry_base_keyword_hints() {
        let ollama = find_by_name("ollama").unwrap();
        assert!(ollama.is_local);
        assert_eq!(ollama.detect_by_base_keyword, Some("11434"));
    }

    #[test]
    fn loopback_detection_covers_common_spellings() {
        for host in [
            "127.0.0.1",
            "localhost",
            "127.0.0.1:8900",
            "http://localhost:8000",
            "127.5.5.5", // whole 127.0.0.0/8 is loopback
            "::1",
            "[::1]:18790",
            "[::1]",
            "https://127.0.0.1:18790/health",
        ] {
            assert!(is_loopback_host(host), "{host} should be loopback");
        }
    }

    #[test]
    fn non_loopback_hosts_are_rejected() {
        for host in [
            "0.0.0.0",
            "::",
            "0.0.0.0:8900",
            "[::]:8900",
            "192.168.1.10",
            "example.com",
        ] {
            assert!(!is_loopback_host(host), "{host} should not be loopback");
        }
    }
}
