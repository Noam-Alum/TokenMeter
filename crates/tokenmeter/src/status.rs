//! The live BAND data for operators, on an address of its own.

use std::io;
use std::sync::Arc;

use axum::extract::State;
use axum::routing::get;
use axum::{Json, Router};
use tokio::net::TcpListener;

use crate::scheduler::{BandStatus, Broker};

/// Serves `GET /band` until the task is dropped.
///
/// # Errors
///
/// Returns the I/O error that stopped the server.
pub async fn serve(listener: TcpListener, broker: Arc<Broker>) -> io::Result<()> {
    let app = Router::new().route("/band", get(band)).with_state(broker);
    axum::serve(listener, app).await
}

async fn band(State(broker): State<Arc<Broker>>) -> Json<BandStatus> {
    Json(broker.status())
}
