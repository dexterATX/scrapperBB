use chromiumoxide::cdp::browser_protocol::target::CreateTargetParams;
use chromiumoxide::Browser;
use futures::StreamExt;
use scrapperv1::config::AppConfig;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let cfg = AppConfig::load();
    let ws = cfg.lightpanda_ws.expect("LIGHTPANDA_WS or .token");
    let (mut browser, mut handler) = Browser::connect(&ws).await?;
    tokio::spawn(async move {
        while let Some(evt) = handler.next().await {
            if evt.is_err() {
                break;
            }
        }
    });
    let targets = browser.fetch_targets().await?;
    println!("targets ({}):", targets.len());
    for t in &targets {
        println!("  type={} url={} attached={}", t.r#type, t.url, t.attached);
    }
    tokio::time::sleep(std::time::Duration::from_secs(3)).await;
    let pages = browser.pages().await?;
    println!("pages(): {}", pages.len());

    browser.start_incognito_context().await?;
    let t0 = std::time::Instant::now();
    let resp = browser
        .execute(CreateTargetParams::new("about:blank"))
        .await?;
    println!("createTarget in {:?}: {:?}", t0.elapsed(), resp.result);
    Ok(())
}
