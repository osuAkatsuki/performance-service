//! The RabbitMQ queue that repair jobs wait in, as JSON messages.

use std::sync::Arc;
use std::time::Duration;

use anyhow::{anyhow, Context as _};
use lapin::options::{
    BasicAckOptions, BasicConsumeOptions, BasicPublishOptions, BasicQosOptions, BasicRejectOptions,
    ConfirmSelectOptions, QueueDeclareOptions,
};
use lapin::publisher_confirm::Confirmation;
use lapin::types::{AMQPValue, FieldTable};
use lapin::{BasicProperties, Channel};
use tokio_stream::StreamExt;

use super::{RepairJob, Repairer};
use crate::context::Context;
use crate::deploy::shared_redis::SharedRedis;

const QUEUE: &str = "repairs";
/// Where RabbitMQ moves the jobs that kept failing, for someone to look at
const ERROR_QUEUE: &str = "repairs_error";
/// How long to wait before each retry of a failed job
const RETRY_DELAYS: [Duration; 2] = [Duration::from_secs(5), Duration::from_secs(60)];
const PERSISTENT: u8 = 2;
/// The queue's priorities are 0 and 1. A beatmap can queue thousands of player stats jobs, which
/// shouldn't hold up the first places of a restricted player.
const MAX_PRIORITY: u8 = 1;

pub struct RepairQueue {
    channel: Channel,
}

impl RepairQueue {
    async fn declare(channel: Channel) -> anyhow::Result<Self> {
        let durable = QueueDeclareOptions {
            durable: true,
            ..Default::default()
        };
        channel
            .queue_declare(ERROR_QUEUE, durable, FieldTable::default())
            .await?;

        let mut arguments = FieldTable::default();
        arguments.insert(
            "x-max-priority".into(),
            AMQPValue::ShortShortUInt(MAX_PRIORITY),
        );
        arguments.insert(
            "x-dead-letter-exchange".into(),
            AMQPValue::LongString("".into()),
        );
        arguments.insert(
            "x-dead-letter-routing-key".into(),
            AMQPValue::LongString(ERROR_QUEUE.into()),
        );
        channel.queue_declare(QUEUE, durable, arguments).await?;

        channel
            .confirm_select(ConfirmSelectOptions::default())
            .await?;
        // One at a time: jobs that share a beatmap or player never overlap
        channel.basic_qos(1, BasicQosOptions::default()).await?;
        Ok(Self { channel })
    }

    /// Returns once RabbitMQ has the job on disk.
    pub async fn publish(&self, job: &RepairJob) -> anyhow::Result<()> {
        let priority = match job {
            RepairJob::Beatmap { .. } | RepairJob::Player { .. } => MAX_PRIORITY,
            RepairJob::PlayerStats { .. } => 0,
        };
        let confirmation = self
            .channel
            .basic_publish(
                "",
                QUEUE,
                BasicPublishOptions::default(),
                &serde_json::to_vec(job)?,
                BasicProperties::default()
                    .with_delivery_mode(PERSISTENT)
                    .with_priority(priority),
            )
            .await?
            .await?;
        match confirmation {
            Confirmation::Ack(_) => Ok(()),
            confirmation => Err(anyhow!("RabbitMQ didn't accept {job:?}: {confirmation:?}")),
        }
    }
}

/// Runs repair jobs until the connection is lost. RabbitMQ gives an unfinished job out again.
pub async fn serve(ctx: Arc<Context>) -> anyhow::Result<()> {
    let channel = ctx.amqp.get().await?.create_channel().await?;
    let repairer = Repairer {
        redis: SharedRedis::new(ctx.redis.clone()),
        queue: RepairQueue::declare(channel.clone()).await?,
        ctx,
    };

    let mut deliveries = channel
        .basic_consume(
            QUEUE,
            "performance-service-repairs",
            BasicConsumeOptions::default(),
            FieldTable::default(),
        )
        .await?;
    while let Some(delivery) = deliveries.next().await {
        let delivery = delivery?;
        match run(&repairer, &delivery.data).await {
            Ok(()) => delivery.ack(BasicAckOptions::default()).await?,
            Err(e) => {
                log::error!(job = String::from_utf8_lossy(&delivery.data), error = format!("{e:#}"); "Repair job failed; moving it to {ERROR_QUEUE}");
                delivery
                    .reject(BasicRejectOptions { requeue: false })
                    .await?;
            }
        }
    }
    Err(anyhow!("RabbitMQ stopped giving out repair jobs"))
}

async fn run(repairer: &Repairer, message: &[u8]) -> anyhow::Result<()> {
    let job: RepairJob = serde_json::from_slice(message).context("not a repair job")?;
    for delay in RETRY_DELAYS {
        match repairer.run(&job).await {
            Ok(()) => return Ok(()),
            Err(e) => {
                log::warn!(job:? = job, error = format!("{e:#}"); "Repair job failed; retrying");
                tokio::time::sleep(delay).await;
            }
        }
    }
    repairer.run(&job).await
}
