use std::{net::SocketAddr, sync::Arc, sync::atomic::Ordering, time::Duration};

use bedrock::BedrockClient;
use clap::Parser;
use client::Client;
use pumpkin_util::version::JavaMinecraftVersion;
use tokio::{net::TcpStream, time::timeout};

mod bedrock;
mod block_remap;
mod client;
mod world;

#[derive(Parser, Debug)]
#[command(version, about, long_about = None)]
pub struct Args {
    #[arg(long)]
    pub ip: String,
    #[arg(short, long, default_value_t = 1)]
    pub count: u32,
    #[arg(short, long, default_value_t = 200)]
    pub delay: u64,
    #[arg(short, long, default_value_t = 5000)]
    pub timeout: u64,

    #[arg(
        long,
        default_value_t = false,
        help = "Connect as Bedrock client over NetherNet"
    )]
    pub bedrock: bool,

    #[arg(long, default_value_t = true, default_missing_value = "true", num_args = 0..=1, action = clap::ArgAction::Set, alias = "enable_spam_message")]
    pub enable_spam_message: bool,
    #[arg(long, default_value = "Please do not spam!", alias = "spam_message")]
    pub spam_message: Option<String>,
    #[arg(long, default_value_t = 150, alias = "spam_message_delay_min")]
    pub spam_message_delay_min: u32,
    #[arg(long, default_value_t = 250, alias = "spam_message_delay_max")]
    pub spam_message_delay_max: u32,

    #[arg(long, default_value_t = true, default_missing_value = "true", num_args = 0..=1, action = clap::ArgAction::Set, alias = "enable_rotation")]
    pub enable_rotation: bool,
    #[arg(long, default_value_t = true, default_missing_value = "true", num_args = 0..=1, action = clap::ArgAction::Set, alias = "enable_swing")]
    pub enable_swing: bool,
    #[arg(long, default_value_t = true, default_missing_value = "true", num_args = 0..=1, action = clap::ArgAction::Set, alias = "enable_movement")]
    pub enable_movement: bool,
    #[arg(long, default_value_t = true, default_missing_value = "true", num_args = 0..=1, action = clap::ArgAction::Set, alias = "enable_jumping")]
    pub enable_jumping: bool,
    #[arg(long, default_value_t = true, default_missing_value = "true", num_args = 0..=1, action = clap::ArgAction::Set, alias = "enable_physics")]
    pub enable_physics: bool,
}

#[tokio::main]
async fn main() {
    simple_logger::init_with_level(log::Level::Info).unwrap();
    let args = Arc::new(Args::parse());
    let address = args.ip.parse::<SocketAddr>().unwrap();
    let bot_count = args.count;
    log::info!(
        "{} Bots will Join {} with a delay of {}ms",
        bot_count,
        address,
        args.delay
    );
    let timeout_dur = Duration::from_millis(args.timeout);
    let timeout_delay = Duration::from_millis(args.delay);

    let mut join_handles = Vec::with_capacity(bot_count as usize * 2);
    if args.bedrock {
        for i in 0..bot_count {
            tokio::time::sleep(timeout_delay).await;
            let username = format!("BOT_{i}");
            let connect_result =
                timeout(timeout_dur, BedrockClient::connect(address, username)).await;

            let client = match connect_result {
                Ok(Ok(c)) => c,
                Ok(Err(e)) => {
                    log::error!(
                        "Bedrock bot {} failed to connect to {}: {}",
                        i + 1,
                        address,
                        e
                    );
                    continue;
                }
                Err(_) => {
                    log::error!(
                        "Bedrock bot {} connection to {} timed out after {}ms",
                        i + 1,
                        address,
                        args.timeout
                    );
                    continue;
                }
            };

            let cloned_args = args.clone();
            let client_tick = client.clone();
            let tick_handle = tokio::spawn(async move {
                let mut tick_interval = tokio::time::interval(Duration::from_millis(50));
                tick_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                while !client_tick.closed.load(Ordering::Relaxed) {
                    tick_interval.tick().await;
                    client_tick.tick(&cloned_args).await;
                }
            });

            let client_proc = client.clone();
            let proc_handle = tokio::spawn(async move {
                while client_proc.process_packets().await {
                    // Keep reading and processing incoming packets
                }
            });

            join_handles.push(tick_handle);
            join_handles.push(proc_handle);
            log::info!("{}/{} Bedrock Bots Joined", i + 1, bot_count);
        }
    } else {
        let protocol = match timeout(timeout_dur, TcpStream::connect(address)).await {
            Ok(Ok(stream)) => client::query_version(stream, address).await,
            Ok(Err(e)) => Err(e.to_string()),
            Err(_) => Err(format!("timed out after {}ms", args.timeout)),
        };
        let protocol = match protocol {
            Ok(protocol) => protocol,
            Err(e) => {
                log::error!("Failed to query the server version at {address}: {e}");
                return;
            }
        };
        let java_version = JavaMinecraftVersion::from_protocol(protocol as u32);
        if !client::SUPPORTED_VERSIONS.contains(&java_version) {
            let supported: Vec<String> = client::SUPPORTED_VERSIONS
                .iter()
                .map(ToString::to_string)
                .collect();
            log::error!(
                "The server speaks protocol {protocol}, which BotMark doesn't support. Supported: {}",
                supported.join(", ")
            );
            return;
        }
        client::set_version(java_version);
        log::info!("Server is on Minecraft {java_version} (protocol {protocol})");

        for i in 0..bot_count {
            tokio::time::sleep(timeout_delay).await;
            let stream_result = timeout(timeout_dur, TcpStream::connect(address)).await;

            let stream = match stream_result {
                Ok(Ok(s)) => s,
                Ok(Err(e)) => {
                    log::error!("Bot {} failed to connect to {}: {}", i + 1, address, e);
                    continue;
                }
                Err(_) => {
                    log::error!(
                        "Bot {} connection to {} timed out after {}ms",
                        i + 1,
                        address,
                        args.timeout
                    );
                    continue;
                }
            };
            let client = Arc::new(Client::new(stream));

            client.join_server(address, format!("BOT_{i}")).await;
            let cloned_args = args.clone();
            let client_tick = client.clone();
            let tick_handle = tokio::spawn(async move {
                let mut tick_interval = tokio::time::interval(Duration::from_millis(50));
                tick_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                while !client_tick.closed.load(Ordering::Relaxed) {
                    tick_interval.tick().await;
                    client_tick.tick(&cloned_args).await;
                }
            });

            let client_proc = client.clone();
            let proc_handle = tokio::spawn(async move {
                while client_proc.process_packets().await {
                    // Keep reading and processing incoming packets without cancellation
                }
            });

            join_handles.push(tick_handle);
            join_handles.push(proc_handle);
            log::info!("{}/{} Bots Joined", i + 1, bot_count);
        }
    }
    // Graceful shutdown on Ctrl+C
    tokio::signal::ctrl_c().await.unwrap();
    log::info!("Shutting down...");

    // Wait for all bot tasks to exit
    for handle in join_handles {
        handle.abort();
    }
}
