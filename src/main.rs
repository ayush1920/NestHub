#[tokio::main]
async fn main() {
    let config = nesthub::AppConfig::from_env();
    nesthub::run_server(config, Vec::new()).await;
}
