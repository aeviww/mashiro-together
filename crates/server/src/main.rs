use std::process::ExitCode;

use relay::config::Config;
use relay::telemetry::log;
use relay::Server;

#[tokio::main]
async fn main() -> ExitCode {
    let config = match Config::load() {
        Ok(value) => value,
        Err(error) => {
            eprintln!("Конфигурация не прочитана: {error}");
            return ExitCode::FAILURE;
        }
    };

    log::init(&config.log.level);

    let server = match Server::bind(config).await {
        Ok(value) => value,
        Err(error) => {
            tracing::error!("не удалось занять порт: {error}");
            return ExitCode::FAILURE;
        }
    };

    tracing::info!("релей слушает {}", server.address());

    match server.serve(relay::app::shutdown::signal()).await {
        Ok(()) => {
            tracing::info!("релей остановлен");
            ExitCode::SUCCESS
        }
        Err(error) => {
            tracing::error!("релей остановлен с ошибкой: {error}");
            ExitCode::FAILURE
        }
    }
}
