use deadpool::managed::Pool;
use lapin::Channel;
use redis::Client;

use crate::{config::Config, models::pool::DbPool};

#[derive(Clone)]
pub struct Context {
    pub config: Config,
    pub database: Pool<DbPool>,
    pub amqp: deadpool_lapin::Pool,
    pub amqp_channel: Channel,
    pub redis: Client,
}
