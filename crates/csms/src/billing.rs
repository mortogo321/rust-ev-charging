//! What a session costs, from what is stored about it.

use chrono::{DateTime, Utc};
use chrono_tz::Tz;
use domain::tariff::{Bill, Range, Reading, Tariff, Usage, rate};
use sqlx::{PgConnection, types::Json};
use uuid::Uuid;

/// Prices a session, as if it ended `now` while it is still running.
///
/// There is no bill without a tariff, or when the session cannot be rated. The latter is logged.
pub async fn price(
    db: &mut PgConnection,
    session: Uuid,
    now: DateTime<Utc>,
) -> sqlx::Result<Option<Bill>> {
    let Some(row) = sqlx::query!(
        r#"SELECT se.started_at, se.ended_at, se.meter_start_wh, sites.time_zone,
            t.definition AS "tariff: Json<Tariff>"
        FROM sessions se
        JOIN stations s ON s.id = se.station_id
        JOIN sites ON sites.id = s.site_id
        JOIN tariffs t ON t.id = se.tariff_id
        WHERE se.id = $1"#,
        session,
    )
    .fetch_optional(&mut *db)
    .await?
    else {
        return Ok(None);
    };
    let readings = sqlx::query_as!(
        Reading,
        r#"SELECT sampled_at AS at, energy_wh AS "energy_wh!" FROM meter_values
        WHERE session_id = $1 AND energy_wh IS NOT NULL
        ORDER BY sampled_at"#,
        session,
    )
    .fetch_all(&mut *db)
    .await?;
    let ended_at = row.ended_at.unwrap_or(now).max(row.started_at);
    let idle = sqlx::query_as!(
        Range,
        r#"SELECT from_at AS from, GREATEST(from_at, COALESCE(to_at, $2)) AS "to!"
        FROM session_idle WHERE session_id = $1
        ORDER BY from_at"#,
        session,
        ended_at,
    )
    .fetch_all(db)
    .await?;

    let Ok(zone) = row.time_zone.parse::<Tz>() else {
        tracing::error!(%session, zone = row.time_zone, "session not priced: unknown time zone");
        return Ok(None);
    };
    let usage = Usage {
        started_at: row.started_at,
        ended_at,
        meter_start_wh: row
            .meter_start_wh
            .or_else(|| readings.first().map(|first| first.energy_wh))
            .unwrap_or_default(),
        readings,
        idle,
    };
    match rate(&row.tariff, zone, &usage) {
        Ok(bill) => Ok(Some(bill)),
        Err(error) => {
            tracing::error!(%session, %error, "session not priced");
            Ok(None)
        }
    }
}
