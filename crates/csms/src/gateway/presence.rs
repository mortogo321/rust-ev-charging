//! Which connection speaks for a station.
//!
//! A station that reconnects may reach another node while its old connection still looks alive.
//! Every new connection therefore raises the epoch of the station, and whatever a connection stores
//! is stored in a transaction that checks the epoch and keeps it from changing.

use std::sync::Arc;

use ocpp::Version;
use serde_json::json;
use sqlx::{Postgres, Transaction};
use uuid::Uuid;

use super::Error;
use crate::{
    App, commands,
    events::{self, Event, Kind},
    live::Change,
};

/// The hold of one connection on its station.
pub(super) struct Presence {
    pub app: Arc<App>,
    pub station: Uuid,
    pub site: Uuid,
    pub epoch: i64,
}

impl Presence {
    /// Takes the station over from whichever connection had it. `None` if the station is disabled.
    pub async fn claim(
        app: Arc<App>,
        station: Uuid,
        version: Version,
    ) -> sqlx::Result<Option<Self>> {
        let mut tx = app.db.begin().await?;
        let Some(row) = sqlx::query!(
            "UPDATE stations SET epoch = epoch + 1, node_id = $2, ocpp_version = $3,
                connected_at = now(), disconnected_at = NULL
            WHERE id = $1 AND enabled
            RETURNING site_id, epoch",
            station,
            app.node,
            version.to_string(),
        )
        .fetch_optional(&mut *tx)
        .await?
        else {
            return Ok(None);
        };
        // An answer to the previous connection can no longer arrive.
        commands::fail_sent(&mut tx, station).await?;
        let event = Event {
            kind: Kind::StationConnected,
            station: Some(station),
            session: None,
            operator: None,
            data: json!({ "ocpp_version": version.to_string() }),
        };
        events::record(&mut tx, event).await?;
        tx.commit().await?;

        app.live.changed(Change::Station(station));
        app.balancer.request(row.site_id);
        Ok(Some(Self {
            app,
            station,
            site: row.site_id,
            epoch: row.epoch,
        }))
    }

    /// Starts a transaction that holds the station: no other connection gets it before the end.
    pub async fn begin(&self) -> Result<Transaction<'static, Postgres>, Error> {
        let mut tx = self.app.db.begin().await?;
        let held = sqlx::query!(
            "SELECT FROM stations WHERE id = $1 AND epoch = $2 FOR SHARE",
            self.station,
            self.epoch,
        )
        .execute(&mut *tx)
        .await?;
        if held.rows_affected() == 0 {
            return Err(Error::Fenced);
        }
        Ok(tx)
    }
}

/// Gives a station up. Does nothing if another connection has it by now.
pub(crate) async fn release(app: &App, station: Uuid, epoch: i64) -> sqlx::Result<()> {
    let mut tx = app.db.begin().await?;
    // The new epoch refuses whatever the old connection still has on its way.
    let Some(site) = sqlx::query_scalar!(
        "UPDATE stations SET epoch = epoch + 1, node_id = NULL, disconnected_at = now()
        WHERE id = $1 AND epoch = $2
        RETURNING site_id",
        station,
        epoch,
    )
    .fetch_optional(&mut *tx)
    .await?
    else {
        return Ok(());
    };
    commands::fail_sent(&mut tx, station).await?;
    let event = Event {
        kind: Kind::StationDisconnected,
        station: Some(station),
        session: None,
        operator: None,
        data: json!({}),
    };
    events::record(&mut tx, event).await?;
    tx.commit().await?;

    app.live.changed(Change::Station(station));
    app.balancer.request(site);
    Ok(())
}
