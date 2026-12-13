//! Connection state and lifecycle for SpacetimeDB.
//!
//! Manages the active connection, lifecycle states, and related resources.

mod reconnect;

use crate::{
    channel_bridge::{Sender, channel_sender, invalidate, register_channel},
    commands::StdbConnectOptions,
    message::{
        DisconnectIntent, StdbConnectErrorMessage, StdbConnectedMessage, StdbDisconnectedMessage,
        StdbDriverErrorMessage, StdbReconnectExhaustedMessage, StdbReconnectedMessage,
        StdbReconnectingMessage,
    },
    reader::{ReadStdbConnectErrorMessage, ReadStdbConnectedMessage, ReadStdbDisconnectedMessage},
    set::StdbSet,
    table::bind_tables,
};
use bevy_app::{App, Plugin, PreUpdate};
use bevy_ecs::prelude::{
    Commands, IntoScheduleConfigs, MessageWriter, Res, Resource, World, resource_exists,
};
use bevy_tasks::{IoTaskPool, Task, block_on, poll_once};
pub use reconnect::StdbReconnectOptions;
pub(crate) use reconnect::{ReconnectPlugin, end_reconnect_cycle};
use spacetimedb_sdk::{
    __codegen::{DbConnection, SpacetimeModule},
    AutomaticReconnectOptions, Compression, ConnectionId, DbConnectionBuilder, DbContext, Error,
    Identity, NextReconnect, Result,
};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};

/// The authentication token for future connection attempts, shared with the SDK's token provider
/// so a session resume can use a token set after the connection was built.
#[derive(Clone, Default)]
pub(crate) struct SharedToken(Arc<Mutex<Option<String>>>);

impl SharedToken {
    pub(crate) fn new(token: Option<String>) -> Self {
        Self(Arc::new(Mutex::new(token)))
    }

    pub(crate) fn get(&self) -> Option<String> {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub(crate) fn set(&self, token: Option<String>) {
        *self.0.lock().unwrap_or_else(|e| e.into_inner()) = token;
    }
}

/// What a closed socket means for the app.
#[derive(Debug)]
enum DisconnectReport {
    /// The SDK resumes the session; the connection stays in place.
    Resuming(StdbReconnectingMessage),
    /// The connection is over.
    Closed(StdbDisconnectedMessage),
}

/// Classifies an SDK `on_disconnect` call.
///
/// `requested` is whether this client asked for the close: the SDK never resumes such a close, and
/// it reports both kinds of close without an error, so only this flag tells them apart. `next` is
/// the SDK's announcement of a session resume.
fn report_disconnect(
    requested: bool,
    err: Option<Error>,
    next: Option<NextReconnect>,
) -> DisconnectReport {
    match (requested, next) {
        (false, Some(next)) => DisconnectReport::Resuming(StdbReconnectingMessage {
            attempt: next.attempt,
            delay: next.delay,
            error: err,
        }),
        (true, _) => DisconnectReport::Closed(StdbDisconnectedMessage {
            result: Ok(DisconnectIntent::Requested),
        }),
        (false, None) => DisconnectReport::Closed(StdbDisconnectedMessage {
            result: err.map_or(Ok(DisconnectIntent::Lost), Err),
        }),
    }
}

/// Stores the in-flight task for a pending connection attempt.
#[derive(Resource)]
pub(crate) struct PendingConnection<C: DbContext + Send + Sync + 'static> {
    task: Task<Result<StdbConnection<C>>>,
    /// Whether the reconnect timer started this attempt.
    retry: bool,
}

/// Internal connection driver configuration.
pub(crate) enum ConnectionDriver<C: DbContext + Send + Sync + 'static> {
    /// Drives the connection from the Bevy schedule each frame.
    FrameTick(fn(&C) -> Result<()>),
    /// Starts connection processing in the background.
    Background(Arc<dyn Fn(&C) + Send + Sync>),
}

impl<C> Clone for ConnectionDriver<C>
where
    C: DbContext + Send + Sync + 'static,
{
    fn clone(&self) -> Self {
        match self {
            Self::FrameTick(frame_tick) => Self::FrameTick(*frame_tick),
            Self::Background(background_driver) => Self::Background(background_driver.clone()),
        }
    }
}

/// Runtime configuration for the active SpacetimeDB connection.
#[derive(Resource)]
pub(crate) struct StdbConnectionConfig<
    C: DbConnection<Module = M> + DbContext + Send + Sync,
    M: SpacetimeModule<DbConnection = C>,
> {
    /// The remote module/database name.
    pub(crate) database_name: String,
    /// The URI of the SpacetimeDB host.
    pub(crate) uri: String,
    /// Optional authentication token.
    pub(crate) token: SharedToken,
    /// The configured connection driver.
    driver: ConnectionDriver<C>,
    /// Compression configuration for the connection.
    compression: Compression,
    /// SDK session resume, if enabled.
    session_resume: Option<AutomaticReconnectOptions>,
    /// Sender for SDK session resume attempts.
    reconnecting_tx: Sender<StdbReconnectingMessage>,
    /// Sender for sessions the SDK resumed.
    reconnected_tx: Sender<StdbReconnectedMessage>,
    /// Sender used by the SpacetimeDB on-connect callback.
    connected_tx: Sender<StdbConnectedMessage>,
    /// Sender used by the SpacetimeDB on-disconnect callback.
    disconnected_tx: Sender<StdbDisconnectedMessage>,
    /// Sender used by the SpacetimeDB on-connection error callback.
    connect_error_tx: Sender<StdbConnectErrorMessage>,
}

impl<C, M> Clone for StdbConnectionConfig<C, M>
where
    C: DbConnection<Module = M> + DbContext + Send + Sync,
    M: SpacetimeModule<DbConnection = C>,
{
    fn clone(&self) -> Self {
        Self {
            database_name: self.database_name.clone(),
            uri: self.uri.clone(),
            token: self.token.clone(),
            driver: self.driver.clone(),
            compression: self.compression,
            session_resume: self.session_resume,
            reconnecting_tx: self.reconnecting_tx.clone(),
            reconnected_tx: self.reconnected_tx.clone(),
            connected_tx: self.connected_tx.clone(),
            disconnected_tx: self.disconnected_tx.clone(),
            connect_error_tx: self.connect_error_tx.clone(),
        }
    }
}

impl<C, M> StdbConnectionConfig<C, M>
where
    C: DbConnection<Module = M> + DbContext + Send + Sync,
    M: SpacetimeModule<DbConnection = C>,
{
    /// Produces a configured [`DbConnectionBuilder`] for this connection.
    ///
    /// [`StdbConnection::disconnect`] sets `disconnect_requested`, and the `on_disconnect`
    /// callback reads it to report the close as [`DisconnectIntent::Requested`] or
    /// [`DisconnectIntent::Lost`]. The SDK reports both kinds of close without an error.
    ///
    /// The callback senders capture the current connection generation, so callbacks from this
    /// connection are discarded once it is closed through [`close_connection`].
    fn connection_builder(&self, disconnect_requested: Arc<AtomicBool>) -> DbConnectionBuilder<M> {
        let connected_tx = self.connected_tx.current();
        let disconnected_tx = self.disconnected_tx.current();
        let connect_error_tx = self.connect_error_tx.current();
        let reconnecting_tx = self.reconnecting_tx.current();
        let disconnect_reconnecting_tx = self.reconnecting_tx.current();
        let reconnected_tx = self.reconnected_tx.current();
        // The token the server issued this session, for resuming a session that never had an
        // application token (a guest).
        let session_token = SharedToken::default();
        let issued_token = session_token.clone();
        let resumed_token = session_token.clone();

        let builder = DbConnectionBuilder::<M>::new()
            .with_database_name(self.database_name.clone())
            .with_uri(self.uri.clone())
            .with_token(self.token.get())
            .with_compression(self.compression)
            .on_connect(move |_ctx, id, token| {
                issued_token.set(Some(token.to_string()));
                let _ = connected_tx.send(StdbConnectedMessage {
                    identity: id,
                    access_token: token.to_string(),
                });
            })
            // `next` is `Some` only while the SDK resumes the session (see `with_session_resume`).
            .on_disconnect(move |_ctx, err, next| {
                let requested = disconnect_requested.swap(false, Ordering::AcqRel);
                match report_disconnect(requested, err, next) {
                    DisconnectReport::Resuming(msg) => {
                        let _ = disconnect_reconnecting_tx.send(msg);
                    }
                    DisconnectReport::Closed(msg) => {
                        let _ = disconnected_tx.send(msg);
                    }
                }
            })
            .on_connect_error(move |_ctx, err, next| match next {
                Some(next) => {
                    let _ = reconnecting_tx.send(StdbReconnectingMessage {
                        attempt: next.attempt,
                        delay: next.delay,
                        error: Some(err),
                    });
                }
                None => {
                    let _ = connect_error_tx.send(StdbConnectErrorMessage { err });
                }
            });

        let Some(options) = self.session_resume else {
            return builder;
        };
        let app_token = self.token.clone();
        builder
            .with_automatic_reconnect_options(options)
            .with_token_provider(move || {
                let token = app_token.get().or_else(|| session_token.get());
                async move {
                    token.ok_or_else(|| spacetimedb_sdk::Error::TokenProvider {
                        message: "No token available to resume the session".into(),
                    })
                }
            })
            .on_automatic_reconnect(move |_ctx, id, token| {
                resumed_token.set(Some(token.to_string()));
                let _ = reconnected_tx.send(StdbReconnectedMessage {
                    identity: id,
                    access_token: token.to_string(),
                });
            })
    }

    /// Builds a SpacetimeDB connection from this config.
    ///
    /// The builder, and with it the generation its callbacks report under, is captured before
    /// this returns, not when the returned future first runs on the I/O pool. The returned
    /// connection is not started automatically.
    ///
    /// The future is `Send` exactly when the SDK's build future is (the opaque type leaks it), as
    /// the I/O pool requires on native targets; the browser build future is not.
    pub(crate) fn build_connection(
        &self,
    ) -> impl Future<Output = Result<StdbConnection<C>>> + 'static
    where
        C: 'static,
        M: 'static,
    {
        let disconnect_requested = Arc::new(AtomicBool::new(false));
        let builder = self.connection_builder(Arc::clone(&disconnect_requested));

        async move {
            #[cfg(not(feature = "browser"))]
            let conn = builder.build()?;
            #[cfg(feature = "browser")]
            let conn = builder.build().await?;

            Ok(StdbConnection {
                conn: Arc::new(conn),
                disconnect_requested,
            })
        }
    }
}

/// Active SpacetimeDB connection [`Resource`].
///
/// Inserted once a connection build succeeds. Will not exist while delayed
/// connection is enabled or before the initial connection attempt completes.
#[derive(Resource)]
pub struct StdbConnection<T: DbContext + 'static> {
    /// The underlying connection context.
    conn: Arc<T>,
    /// Set by [`Self::disconnect`], and read by this connection's `on_disconnect` callback.
    disconnect_requested: Arc<AtomicBool>,
}

impl<T: DbContext> StdbConnection<T> {
    /// Returns the current database view.
    pub fn db(&self) -> &T::DbView {
        self.conn.db()
    }

    /// Returns access to the module reducers.
    pub fn reducers(&self) -> &T::Reducers {
        self.conn.reducers()
    }

    /// Returns access to the module procedures.
    pub fn procedures(&self) -> &T::Procedures {
        self.conn.procedures()
    }

    /// Returns `true` if the underlying SDK connection is currently active.
    ///
    /// This is `false` while the SDK resumes a lost session; see [`Self::is_reconnecting`].
    pub fn is_active(&self) -> bool {
        self.conn.is_active()
    }

    /// Returns `true` while the SDK waits for or establishes a session resume.
    ///
    /// Only possible with [`StdbPlugin::with_session_resume`](crate::prelude::StdbPlugin::with_session_resume).
    /// The client cache keeps its last state meanwhile.
    pub fn is_reconnecting(&self) -> bool {
        self.conn.is_reconnecting()
    }

    /// Closes the connection to the SpacetimeDB server.
    ///
    /// The resulting [`StdbDisconnectedMessage`](crate::prelude::StdbDisconnectedMessage) reports
    /// [`DisconnectIntent::Requested`], so reconnect does not retry it. Only this method and
    /// [`StdbCommands::disconnect`](crate::prelude::StdbCommands::disconnect) mark a close as
    /// requested; a close made through an SDK context is reported as lost.
    pub fn disconnect(&self) -> Result<()> {
        // Set even if the SDK refuses: it only refuses a connection that is already closing,
        // and that close still counts as requested.
        self.disconnect_requested.store(true, Ordering::Release);
        self.conn.disconnect()
    }

    /// Returns a builder for database subscriptions.
    pub fn subscription_builder(&self) -> T::SubscriptionBuilder {
        self.conn.subscription_builder()
    }

    /// Returns the [`Identity`] of the current connection.
    pub fn identity(&self) -> Identity {
        self.conn.identity()
    }

    /// Returns the [`Identity`] of the current connection, if available.
    pub fn try_identity(&self) -> Option<Identity> {
        self.conn.try_identity()
    }

    /// Returns the current session's [`ConnectionId`].
    pub fn connection_id(&self) -> ConnectionId {
        self.conn.connection_id()
    }

    /// Returns the current session's [`ConnectionId`], if available.
    pub fn try_connection_id(&self) -> Option<ConnectionId> {
        self.conn.try_connection_id()
    }
}

/// Internal plugin for the SpacetimeDB connection lifecycle.
///
/// Installs the resources and systems for eager or delayed startup, native or
/// browser connection building, and deferred table binding.
pub(crate) struct StdbConnectionPlugin<
    C: DbConnection<Module = M> + DbContext + Send + Sync,
    M: SpacetimeModule<DbConnection = C>,
> {
    /// The remote module/database name.
    pub database_name: String,
    /// The URI of the SpacetimeDB host.
    pub uri: String,
    /// The authentication token for the connection.
    pub token: Option<String>,
    /// Starts the initial connection when the plugin is built.
    pub eager_connection: bool,
    /// The configured connection driver.
    pub driver: ConnectionDriver<C>,
    /// Compression configuration for the connection.
    pub compression: Compression,
    /// SDK session resume, if enabled.
    pub session_resume: Option<AutomaticReconnectOptions>,
}

impl<
    C: DbConnection<Module = M> + DbContext + Send + Sync + 'static,
    M: SpacetimeModule<DbConnection = C> + 'static,
> Plugin for StdbConnectionPlugin<C, M>
{
    /// Initializes connection state, resources, and lifecycle systems.
    fn build(&self, app: &mut App) {
        register_channel::<StdbConnectedMessage>(app);
        register_channel::<StdbDisconnectedMessage>(app);
        register_channel::<StdbConnectErrorMessage>(app);
        register_channel::<StdbReconnectingMessage>(app);
        register_channel::<StdbReconnectedMessage>(app);

        let world = app.world();
        app.insert_resource(StdbConnectionConfig::<C, M> {
            database_name: self.database_name.clone(),
            uri: self.uri.clone(),
            token: SharedToken::new(self.token.clone()),
            driver: self.driver.clone(),
            compression: self.compression,
            session_resume: self.session_resume,
            reconnecting_tx: channel_sender::<StdbReconnectingMessage>(world),
            reconnected_tx: channel_sender::<StdbReconnectedMessage>(world),
            connected_tx: channel_sender::<StdbConnectedMessage>(world),
            disconnected_tx: channel_sender::<StdbDisconnectedMessage>(world),
            connect_error_tx: channel_sender::<StdbConnectErrorMessage>(world),
        });

        app.add_systems(
            PreUpdate,
            sync_connection_resource::<C>.in_set(StdbSet::StateSync),
        );

        app.add_systems(
            PreUpdate,
            poll_pending_connection::<C, M>
                .run_if(resource_exists::<PendingConnection<C>>)
                .in_set(StdbSet::Connection),
        );

        app.add_message::<StdbDriverErrorMessage>();
        app.add_message::<StdbReconnectExhaustedMessage>();
        if let ConnectionDriver::FrameTick(frame_tick) = self.driver {
            app.add_systems(
                PreUpdate,
                (move |conn: Res<StdbConnection<C>>,
                       mut errors: MessageWriter<StdbDriverErrorMessage>| {
                    match frame_tick(conn.conn.as_ref()) {
                        Ok(()) => {}
                        // An error that ends the connection is reported by the SDK's
                        // `on_disconnect` or `on_connect_error` callback instead.
                        Err(_) if !conn.is_active() => {}
                        Err(err) => {
                            errors.write(StdbDriverErrorMessage { err });
                        }
                    }
                })
                .in_set(StdbSet::Drive)
                .run_if(resource_exists::<StdbConnection<C>>),
            );
        }

        if self.eager_connection {
            start_attempt::<C, M>(app.world_mut(), StdbConnectOptions::default(), false);
        }
    }
}

/// Starts a connection attempt, first applying the `Some` fields of `options` to the stored
/// settings.
///
/// `retry` marks an attempt the reconnect timer started, which an explicit connect replaces.
pub(crate) fn start_attempt<C, M>(world: &mut World, options: StdbConnectOptions, retry: bool)
where
    C: DbConnection<Module = M> + DbContext + Send + Sync + 'static,
    M: SpacetimeModule<DbConnection = C> + 'static,
{
    let build = {
        let mut config = world.resource_mut::<StdbConnectionConfig<C, M>>();
        if let Some(uri) = options.uri {
            config.uri = uri;
        }
        if let Some(database_name) = options.database_name {
            config.database_name = database_name;
        }
        if let Some(token) = options.token {
            config.token.set(Some(token));
        }
        config.build_connection()
    };

    let task = IoTaskPool::get().spawn(build);
    world.insert_resource(PendingConnection::<C> { task, retry });
}

/// Drops the connection attempt in flight if the reconnect timer started it.
pub(crate) fn cancel_retry<C: DbContext + Send + Sync + 'static>(world: &mut World) {
    if world
        .get_resource::<PendingConnection<C>>()
        .is_some_and(|pending| pending.retry)
    {
        world.remove_resource::<PendingConnection<C>>();
    }
}

/// Closes the active connection and drops any attempt in flight, ending the reconnect cycle.
///
/// This starts a new connection generation: callbacks the closed connection or a dropped attempt
/// still delivers are discarded, and so are any of their messages not yet read. Its own
/// `on_disconnect` report is discarded with them (and a frame-driven connection is never advanced
/// again to send one), so the close is reported here instead.
pub(crate) fn close_connection<C, M>(world: &mut World)
where
    C: DbConnection<Module = M> + DbContext + Send + Sync + 'static,
    M: SpacetimeModule<DbConnection = C> + 'static,
{
    end_reconnect_cycle(world);
    invalidate(world);
    world.remove_resource::<PendingConnection<C>>();
    let Some(conn) = world.remove_resource::<StdbConnection<C>>() else {
        return;
    };

    // A requested close the callback has not reported yet: either this one, or an earlier one
    // still waiting for the server. A session being resumed is open as far as the app knows.
    let unreported = conn.is_active()
        || conn.is_reconnecting()
        || conn.disconnect_requested.load(Ordering::Acquire);
    let _ = conn.disconnect();
    if unreported {
        world.write_message(StdbDisconnectedMessage {
            result: Ok(DisconnectIntent::Requested),
        });
    }
}

/// Polls the pending connection attempt, activating the connection once it resolves.
fn poll_pending_connection<
    C: DbConnection<Module = M> + DbContext + Send + Sync + 'static,
    M: SpacetimeModule<DbConnection = C> + 'static,
>(
    world: &mut World,
) {
    let Some(mut pending) = world.get_resource_mut::<PendingConnection<C>>() else {
        return;
    };
    let Some(result) = block_on(poll_once(&mut pending.task)) else {
        return;
    };
    world.remove_resource::<PendingConnection<C>>();

    match result {
        Ok(conn) => {
            // Bind the table callbacks before the driver starts or any subscription is applied,
            // so no row arrives before its callback exists.
            bind_tables::<C, M>(world, conn.db());

            let config = world.resource::<StdbConnectionConfig<C, M>>();
            if let ConnectionDriver::Background(background_driver) = &config.driver {
                background_driver(conn.conn.as_ref());
            }

            // Remove the old connection first, so the new one is always seen as added.
            if let Some(prev_conn) = world.remove_resource::<StdbConnection<C>>() {
                let _ = prev_conn.disconnect();
            }
            world.insert_resource(conn);
        }
        Err(err) => {
            world.write_message(StdbConnectErrorMessage { err });
        }
    }
}

/// Removes the [`StdbConnection`] once the SDK reports it closed.
///
/// A connection that closes before its handshake completes is reported as a connect error, so
/// connect errors are checked as well as disconnects. A connection the SDK is resuming is kept,
/// even when it dropped in the same frame it connected.
fn sync_connection_resource<C: DbContext + Send + Sync + 'static>(
    mut connected: ReadStdbConnectedMessage,
    mut disconnected: ReadStdbDisconnectedMessage,
    mut connect_errors: ReadStdbConnectErrorMessage,
    conn: Option<Res<StdbConnection<C>>>,
    mut commands: Commands,
) {
    let reported =
        connected.read().count() + disconnected.read().count() + connect_errors.read().count();
    if reported > 0 && conn.is_some_and(|conn| !conn.is_active() && !conn.is_reconnecting()) {
        commands.remove_resource::<StdbConnection<C>>();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn next() -> Option<NextReconnect> {
        Some(NextReconnect {
            attempt: 1,
            delay: Duration::from_secs(1),
        })
    }

    #[test]
    fn a_lost_session_with_a_scheduled_resume_is_reported_as_resuming() {
        let report = report_disconnect(false, Some(Error::Disconnected), next());
        let DisconnectReport::Resuming(msg) = report else {
            panic!("expected a resume, got {report:?}");
        };
        assert_eq!((msg.attempt, msg.delay), (1, Duration::from_secs(1)));
        assert!(matches!(msg.error, Some(Error::Disconnected)));
    }

    #[test]
    fn a_requested_close_is_never_reported_as_resuming() {
        for next in [next(), None] {
            let report = report_disconnect(true, None, next);
            assert!(matches!(
                report,
                DisconnectReport::Closed(StdbDisconnectedMessage {
                    result: Ok(DisconnectIntent::Requested)
                })
            ));
        }
    }

    #[test]
    fn a_lost_session_without_a_resume_is_reported_as_lost_or_failed() {
        assert!(matches!(
            report_disconnect(false, None, None),
            DisconnectReport::Closed(StdbDisconnectedMessage {
                result: Ok(DisconnectIntent::Lost)
            })
        ));
        assert!(matches!(
            report_disconnect(false, Some(Error::Disconnected), None),
            DisconnectReport::Closed(StdbDisconnectedMessage { result: Err(_) })
        ));
    }

    #[test]
    fn a_shared_token_is_seen_by_every_clone() {
        let token = SharedToken::new(None);
        let provider_view = token.clone();
        token.set(Some("fresh".into()));
        assert_eq!(provider_view.get().as_deref(), Some("fresh"));
        token.set(None);
        assert_eq!(provider_view.get(), None);
    }
}
