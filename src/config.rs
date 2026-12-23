use std::path::PathBuf;

#[derive(clap::Parser, Clone)]
pub struct Config {
    #[clap(long, env)]
    pub app_component: String,

    #[clap(long, env)]
    pub api_host: Option<String>,

    #[clap(long, env)]
    pub api_port: Option<u16>,

    #[clap(long, env)]
    pub database_host: String,

    #[clap(long, env)]
    pub database_port: u16,

    #[clap(long, env)]
    pub database_username: String,

    #[clap(long, env)]
    pub database_password: String,

    #[clap(long, env)]
    pub database_name: String,

    #[clap(long, env)]
    pub database_pool_max_size: usize,

    #[clap(long, env)]
    pub amqp_host: String,

    #[clap(long, env)]
    pub amqp_port: u16,

    #[clap(long, env)]
    pub amqp_username: String,

    #[clap(long, env)]
    pub amqp_password: String,

    #[clap(long, env)]
    pub amqp_pool_max_size: usize,

    #[clap(long, env)]
    pub redis_host: String,

    #[clap(long, env)]
    pub redis_port: u16,

    #[clap(long, env)]
    pub redis_username: Option<String>,

    #[clap(long, env)]
    pub redis_password: Option<String>,

    #[clap(long, env)]
    pub redis_database: i64,

    #[clap(long, env)]
    pub redis_use_ssl: bool,

    #[clap(long, env)]
    pub beatmaps_service_base_url: String,

    /// A folder of `<beatmap_id>.osu` files, such as one synced from beatmaps-service's storage
    #[clap(long, env)]
    pub osu_files_dir: Option<PathBuf>,
}
