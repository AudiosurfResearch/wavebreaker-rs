use std::collections::HashMap;

use axum::extract::rejection::RawFormRejection;
use axum::extract::{FromRef, FromRequest, RawForm};
use axum::{extract::Request, http::StatusCode};
use diesel_async::RunQueryDsl;
use serde::de::DeserializeOwned;

use crate::models::players::Player;
use crate::util::errors::IntoRouteError;
use crate::util::steam::ticket_auth;
use crate::{util::errors::RouteError, AppState};

/// Helper extractor that verifies Steam auth tickets Audiosurf sends and associates them with a Wavebreaker player
/// There was a time where every route just did that manually and it was AWFUL
#[derive(Debug, Clone)]
pub struct SteamAuthForm<T> {
    pub payload: T,
    pub player: Player,
}

impl<T, S> FromRequest<S> for SteamAuthForm<T>
where
    T: DeserializeOwned,
    S: Send + Sync,
    AppState: FromRef<S>,
    RawForm: FromRequest<S, Rejection = RawFormRejection>,
{
    type Rejection = RouteError;

    async fn from_request(req: Request, state: &S) -> Result<Self, Self::Rejection> {
        let RawForm(raw) = RawForm::from_request(req, &state).await?;
        let state = AppState::from_ref(state);
        let form_map: HashMap<String, String> = serde_urlencoded::from_bytes(&raw)?;

        if let Some(ticket) = form_map.get("ticket") {
            let steam_player = ticket_auth(&ticket, &state.steam_api, &state.redis)
                .await
                .http_error(
                    "Failed to authenticate with Steam",
                    StatusCode::UNAUTHORIZED,
                )?;

            let mut conn = state.db.get().await?;

            let player: Player = Player::find_by_steam_id(steam_player)
                .first::<Player>(&mut conn)
                .await?;

            sentry::configure_scope(|scope| {
                scope.set_user(Some(sentry::User {
                    id: Some(player.id.to_string()),
                    username: Some(player.username.to_string()),
                    ..Default::default()
                }));
            });

            let parsed_form: T = serde_urlencoded::from_bytes(&raw)?;
            Ok(Self {
                payload: parsed_form,
                player,
            })
        } else {
            Err(RouteError::new_unauthorized())
        }
    }
}
