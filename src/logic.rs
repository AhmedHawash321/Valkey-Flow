pub struct ValkeyConfig {
    pub url: String,
    pub stream: String,
    pub g1: String,
    pub g2: String,
}

impl ValkeyConfig {
    pub fn from_env() -> Self {
        dotenvy::dotenv().ok();

        Self {
            url: std::env::var("VALKEY_URL")
                .unwrap_or_else(|_| "redis://127.0.0.1:6379".to_string()),
            stream: std::env::var("PRIMARY_STREAM").unwrap_or_else(|_| "stream-c05".to_string()),
            g1: std::env::var("GROUP_ONE").unwrap_or_else(|_| "group_01".to_string()),
            g2: std::env::var("GROUP_TWO").unwrap_or_else(|_| "group_02".to_string()),
        }
    }
}
