const EXACT_DENYLIST: &[&str] = &[
    "AMQP_URL",
    "AUTHORIZATION",
    "DATABASE_URL",
    "DIRECT_URL",
    "DSN",
    "GIT_ASKPASS",
    "GOOGLE_APPLICATION_CREDENTIALS",
    "GPG_AGENT_INFO",
    "KUBECONFIG",
    "MONGODB_URI",
    "MONGO_URL",
    "MYSQL_URL",
    "NETRC",
    "PGPASSFILE",
    "POSTGRESQL_URL",
    "POSTGRES_URL",
    "RABBITMQ_URL",
    "REDIS_URL",
    "SSH_ASKPASS",
    "SSH_AUTH_SOCK",
];

const PREFIX_DENYLIST: &[&str] = &[
    "ANTHROPIC_",
    "AWS_",
    "AZURE_",
    "DEVOS_",
    "GCP_",
    "GEMINI_",
    "GH_",
    "GITHUB_",
    "NPM_",
    "OPENAI_",
    "PYPI_",
    "STRIPE_",
];

const SUFFIX_DENYLIST: &[&str] = &["_AUTHORIZATION", "_DSN"];

const SUBSTRING_DENYLIST: &[&str] = &[
    "ACCESS_KEY",
    "ANON_KEY",
    "APIKEY",
    "API_KEY",
    "AUTH_KEY",
    "COOKIE",
    "CREDENTIAL",
    "ENCRYPTION_KEY",
    "HMAC_KEY",
    "JWT_KEY",
    "MASTER_KEY",
    "PASSWD",
    "PASSWORD",
    "PRIVATE_KEY",
    "ROLE_KEY",
    "SECRET",
    "SESSION_ID",
    "SESSION_KEY",
    "SIGNING_KEY",
    "TOKEN",
    "WEBHOOK_KEY",
];

pub fn is_denied_env_name(name: &str) -> bool {
    let upper = name.to_ascii_uppercase();
    EXACT_DENYLIST.contains(&upper.as_str())
        || PREFIX_DENYLIST
            .iter()
            .any(|prefix| upper.starts_with(prefix))
        || SUFFIX_DENYLIST.iter().any(|suffix| upper.ends_with(suffix))
        || SUBSTRING_DENYLIST
            .iter()
            .any(|needle| upper.contains(needle))
}
