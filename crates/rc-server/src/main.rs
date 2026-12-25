#![forbid(unsafe_code)]

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt::init();
    let room_name = std::env::args().nth(1).unwrap_or_else(|| "Cordex Server".into());
    let handle = rc_net::host_room(room_name.clone(), "Server".into()).await?;
    // Standalone server does not consume UI events; drop receiver to avoid buffering attachments
    drop(handle.event_rx);
    println!("Cordex standalone server running for room '{room_name}'");
    println!("Invite code:\n{}", handle.invite_code);
    tokio::signal::ctrl_c().await?;
    let _ = handle.cmd_tx.try_send(rc_net::NetCommand::Disconnect);
    Ok(())
}
