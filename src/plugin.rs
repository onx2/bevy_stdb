use crate::{
    channel_bridge::{ChannelBridgePlugin, register_channel},
    connection::{ConnectionDriver, ReconnectPlugin, StdbConnectionPlugin, StdbReconnectOptions},
    set::StdbSet,
    subscription::SubscriptionsPlugin,
    table::{OnDelete, OnInsert, OnUpdate, TableCapability, TableRegistry, TableSource},
};
use bevy_app::{App, Plugin, PreUpdate};
use bevy_ecs::prelude::{IntoScheduleConfigs, Message};
use spacetimedb_sdk::{
    __codegen::{DbConnection, SpacetimeModule, SubscriptionBuilder},
    AutomaticReconnectOptions, Compression, DbContext, SubscriptionHandle,
};
use std::{hash::Hash, sync::Arc};

/// Primary plugin for configuring `bevy_stdb`.
///
/// # Example
///
/// ```ignore
/// app.add_plugins(
///     StdbPlugin::<DbConnection, Module>::default()
///         .with_database_name("my_module")
///         .with_uri("http://localhost:3000")
///         .with_background_driver(DbConnection::run_threaded)
///         .with_reconnect(StdbReconnectOptions::default())
///         .with_subscriptions::<SubKey>()
///         .add_table::<ChatMessageTableAccessor>()
/// )
/// .add_systems(Update, subscribe_on_connected);
///
/// fn subscribe_on_connected(
///     mut connected: ReadStdbConnectedMessage,
///     mut subs: ResMut<StdbSubscriptions<SubKey, Module>>,
/// ) {
///     if connected.read().next().is_some() {
///         subs.subscribe_sql(SubKey::Chat, "SELECT * FROM chat_message");
///     }
/// }
/// ```
///
/// # One plugin per app
///
/// An [`App`] supports a single `StdbPlugin`, and so a single module. The connection messages,
/// the reconnect state, and the table reader bookkeeping are not keyed by module, so a second
/// plugin would share them with the first.
///
/// # Panics
///
/// Panics during [`Plugin::build`] if required connection settings are
/// missing.
pub struct StdbPlugin<
    C: DbConnection<Module = M> + DbContext + Send + Sync,
    M: SpacetimeModule<DbConnection = C>,
> {
    database_name: Option<String>,
    uri: Option<String>,
    token: Option<String>,
    compression: Option<Compression>,
    eager_connection: bool,
    driver: Option<ConnectionDriver<C>>,
    reconnect_options: Option<StdbReconnectOptions>,
    session_resume: Option<AutomaticReconnectOptions>,
    subscriptions_initializer: Option<fn(&mut App)>,
    table_registry: TableRegistry<C>,
    channel_registrations: Vec<fn(&mut App)>,
}

impl<C: DbConnection<Module = M> + DbContext + Send + Sync, M: SpacetimeModule<DbConnection = C>>
    Default for StdbPlugin<C, M>
{
    fn default() -> Self {
        Self {
            database_name: None,
            uri: None,
            token: None,
            compression: None,
            eager_connection: false,
            driver: None,
            reconnect_options: None,
            session_resume: None,
            subscriptions_initializer: None,
            table_registry: TableRegistry::default(),
            channel_registrations: Vec::new(),
        }
    }
}

impl<C: DbConnection<Module = M> + DbContext + Send + Sync, M: SpacetimeModule<DbConnection = C>>
    StdbPlugin<C, M>
{
    /// Starts the initial connection when the plugin is built.
    ///
    /// Without this option, start connections from a system with [`StdbCommands::connect`](crate::prelude::StdbCommands::connect).
    pub fn with_eager_connection(mut self) -> Self {
        self.eager_connection = true;
        self
    }

    /// Sets the function used to drive the connection from the Bevy schedule.
    ///
    /// Use this when you want the active connection to be progressed from Bevy's
    /// schedules instead of in a background task. Internally, `bevy_stdb` runs
    /// this driver from [`PreUpdate`](bevy_app::PreUpdate).
    ///
    /// Exactly one connection driver must be configured for the plugin.
    ///
    /// # Example
    ///
    /// ```ignore
    /// StdbPlugin::<DbConnection, RemoteModule>::default()
    ///     .with_database_name("my_module")
    ///     .with_uri("http://localhost:3000")
    ///     .with_frame_driver(DbConnection::frame_tick)
    /// ```
    ///
    /// # Panics
    ///
    /// Panics if a connection driver has already been configured.
    pub fn with_frame_driver(mut self, frame_tick: fn(&C) -> spacetimedb_sdk::Result<()>) -> Self {
        assert!(
            self.driver.is_none(),
            "only one connection driver may be configured"
        );
        self.driver = Some(ConnectionDriver::FrameTick(frame_tick));
        self
    }

    /// Sets the function used to drive the connection in the background.
    ///
    /// Use this when the underlying SDK connection should manage its own
    /// progress outside the Bevy frame loop. The return value of
    /// `background_driver` is ignored.
    ///
    /// Exactly one connection driver must be configured for the plugin.
    ///
    /// # Examples
    ///
    /// Native targets typically use `run_threaded`:
    ///
    /// ```ignore
    /// StdbPlugin::<DbConnection, RemoteModule>::default()
    ///     .with_database_name("my_module")
    ///     .with_uri("http://localhost:3000")
    ///     .with_background_driver(DbConnection::run_threaded)
    /// ```
    ///
    /// Browser targets use the generated async helper instead:
    ///
    /// ```ignore
    /// StdbPlugin::<DbConnection, RemoteModule>::default()
    ///     .with_database_name("my_module")
    ///     .with_uri("http://localhost:3000")
    ///     .with_background_driver(DbConnection::run_background_task)
    /// ```
    ///
    /// To support both, select the driver with `cfg`:
    ///
    /// ```ignore
    /// #[cfg(target_arch = "wasm32")]
    /// let driver = DbConnection::run_background_task;
    /// #[cfg(not(target_arch = "wasm32"))]
    /// let driver = DbConnection::run_threaded;
    ///
    /// StdbPlugin::<DbConnection, RemoteModule>::default()
    ///     .with_database_name("my_module")
    ///     .with_uri("http://localhost:3000")
    ///     .with_background_driver(driver)
    /// ```
    ///
    /// # Panics
    ///
    /// Panics if a connection driver has already been configured.
    pub fn with_background_driver<R>(mut self, background_driver: fn(&C) -> R) -> Self
    where
        R: 'static,
    {
        assert!(
            self.driver.is_none(),
            "only one connection driver may be configured"
        );
        self.driver = Some(ConnectionDriver::Background(Arc::new(move |conn: &C| {
            let _ = background_driver(conn);
        })));
        self
    }

    /// Sets the remote database name.
    ///
    /// # Panics
    ///
    /// Panics if called more than once.
    pub fn with_database_name(mut self, name: impl Into<String>) -> Self {
        assert!(
            self.database_name.is_none(),
            "`with_database_name()` may only be called once"
        );
        self.database_name = Some(name.into());
        self
    }

    /// Sets the SpacetimeDB host URI.
    ///
    /// # Panics
    ///
    /// Panics if called more than once.
    pub fn with_uri(mut self, uri: impl Into<String>) -> Self {
        assert!(self.uri.is_none(), "`with_uri()` may only be called once");
        self.uri = Some(uri.into());
        self
    }

    /// Sets the authentication token used for the initial connection.
    ///
    /// If a token is provided at runtime, the most recently provided token becomes the
    /// stored token used for subsequent reconnect attempts.
    ///
    /// # Panics
    ///
    /// Panics if called more than once.
    pub fn with_token(mut self, token: impl Into<String>) -> Self {
        assert!(
            self.token.is_none(),
            "`with_token()` may only be called once"
        );
        self.token = Some(token.into());
        self
    }

    /// Sets the connection compression mode.
    ///
    /// # Panics
    ///
    /// Panics if called more than once.
    pub fn with_compression(mut self, compression: Compression) -> Self {
        assert!(
            self.compression.is_none(),
            "`with_compression()` may only be called once"
        );
        self.compression = Some(compression);
        self
    }

    /// Binds table capabilities for a generated table accessor.
    ///
    /// The other table methods are shorthand for this: `bind_insert` and its siblings bind one
    /// capability, and `add_table` and its siblings bind the capabilities that suit a kind of
    /// table. They can be mixed freely.
    ///
    /// Each capability binds SDK row callbacks that send to the row type's
    /// [`TableChange`](crate::prelude::TableChange) stream, and decides which table readers can be
    /// used. Binding is idempotent: a callback that is already bound is not bound again. Reading a
    /// stream whose callbacks were never bound panics, naming the missing callback. Each capability
    /// constructor checks the matching SDK trait at compile time.
    ///
    /// # Example
    ///
    /// ```ignore
    /// .bind::<PlayerTableAccessor>([
    ///     TableCapability::insert(),
    ///     TableCapability::delete(),
    ///     TableCapability::update(),
    /// ])
    /// ```
    pub fn bind<TTable: TableSource<C>>(
        mut self,
        capabilities: impl IntoIterator<Item = TableCapability<C, TTable>>,
    ) -> Self {
        self.table_registry.bind(capabilities);
        self
    }

    /// Binds inserted rows of a generated table accessor, for
    /// [`ReadInsertMessage`](crate::prelude::ReadInsertMessage).
    pub fn bind_insert<TTable: OnInsert<C>>(self) -> Self {
        self.bind([TableCapability::<C, TTable>::insert()])
    }

    /// Binds deleted rows of a generated table accessor, for
    /// [`ReadDeleteMessage`](crate::prelude::ReadDeleteMessage).
    pub fn bind_delete<TTable: OnDelete<C>>(self) -> Self {
        self.bind([TableCapability::<C, TTable>::delete()])
    }

    /// Binds updated rows of a generated table accessor, for
    /// [`ReadUpdateMessage`](crate::prelude::ReadUpdateMessage).
    pub fn bind_update<TTable: OnUpdate<C>>(self) -> Self {
        self.bind([TableCapability::<C, TTable>::update()])
    }

    /// Binds inserted and updated rows of a generated table accessor, for
    /// [`ReadInsertUpdateMessage`](crate::prelude::ReadInsertUpdateMessage).
    ///
    /// Shorthand for [`Self::bind_insert`] and [`Self::bind_update`] together.
    pub fn bind_insert_update<TTable: OnInsert<C> + OnUpdate<C>>(self) -> Self {
        self.bind([TableCapability::<C, TTable>::insert_update()])
    }

    /// Registers a table with a primary key: every change kind, and every reader.
    ///
    /// # Example
    ///
    /// ```ignore
    /// .add_table::<PlayerTableAccessor>()
    /// ```
    pub fn add_table<TTable: OnInsert<C> + OnDelete<C> + OnUpdate<C>>(self) -> Self {
        self.bind::<TTable>([
            TableCapability::insert(),
            TableCapability::delete(),
            TableCapability::update(),
        ])
    }

    /// Registers a table with a primary key, as [`Self::add_table`] does, with the SpacetimeDB
    /// context on every change. See [`TableCapability::ctx`].
    ///
    /// # Example
    ///
    /// ```ignore
    /// .add_table_with_ctx::<PlayerTableAccessor>()
    /// ```
    pub fn add_table_with_ctx<TTable: OnInsert<C> + OnDelete<C> + OnUpdate<C>>(self) -> Self {
        self.bind::<TTable>([
            TableCapability::insert(),
            TableCapability::delete(),
            TableCapability::update(),
            TableCapability::ctx(),
        ])
    }

    /// Registers a table without a primary key: inserts and deletes. Without a key the SDK
    /// cannot pair an old row with a new one, so there are no updates to read.
    ///
    /// # Example
    ///
    /// ```ignore
    /// .add_table_without_pk::<NearbyMonstersTableAccessor>()
    /// ```
    pub fn add_table_without_pk<TTable: OnInsert<C> + OnDelete<C>>(self) -> Self {
        self.bind::<TTable>([TableCapability::insert(), TableCapability::delete()])
    }

    /// Registers a table without a primary key, as [`Self::add_table_without_pk`] does, with the
    /// SpacetimeDB context on every change. See [`TableCapability::ctx`].
    pub fn add_table_without_pk_with_ctx<TTable: OnInsert<C> + OnDelete<C>>(self) -> Self {
        self.bind::<TTable>([
            TableCapability::insert(),
            TableCapability::delete(),
            TableCapability::ctx(),
        ])
    }

    /// Registers a view: inserts and deletes.
    ///
    /// # Example
    ///
    /// ```ignore
    /// .add_view::<CharacterSelectionScreenViewTableAccessor>()
    /// ```
    pub fn add_view<TTable: OnInsert<C> + OnDelete<C>>(self) -> Self {
        self.bind::<TTable>([TableCapability::insert(), TableCapability::delete()])
    }

    /// Registers a view, as [`Self::add_view`] does, with the SpacetimeDB context on every change.
    /// See [`TableCapability::ctx`].
    pub fn add_view_with_ctx<TTable: OnInsert<C> + OnDelete<C>>(self) -> Self {
        self.bind::<TTable>([
            TableCapability::insert(),
            TableCapability::delete(),
            TableCapability::ctx(),
        ])
    }

    /// Registers an event table: inserts only.
    ///
    /// # Example
    ///
    /// ```ignore
    /// .add_event_table::<LogEventsTableAccessor>()
    /// ```
    pub fn add_event_table<TTable: OnInsert<C>>(self) -> Self {
        self.bind::<TTable>([TableCapability::insert()])
    }

    /// Registers an event table, as [`Self::add_event_table`] does, with the SpacetimeDB context on
    /// every inserted row. See [`TableCapability::ctx`].
    pub fn add_event_table_with_ctx<TTable: OnInsert<C>>(self) -> Self {
        self.bind::<TTable>([TableCapability::insert(), TableCapability::ctx()])
    }

    /// Registers a bridged message channel for `T`.
    ///
    /// Installs `Messages<T>` and stores a `Sender<T>` retrievable from
    /// [`StdbChannels`](crate::prelude::StdbChannels). Move that sender into any
    /// callback or task running off the Bevy schedule — a reducer or procedure
    /// `_then` handler, an HTTP response handler, an `IoTaskPool` task — and
    /// forward with `tx.send(message)`. Read with `MessageReader<T>`.
    ///
    /// # Example
    ///
    /// ```ignore
    /// #[derive(Message)]
    /// struct CharacterCreated { result: ReducerResult }
    ///
    /// // setup:
    /// .add_channel_message::<CharacterCreated>()
    ///
    /// // in a system:
    /// let tx = channels.sender::<CharacterCreated>();
    /// conn.reducers().create_character_then(name, move |_ctx, result| {
    ///     let _ = tx.send(CharacterCreated { result });
    /// });
    /// ```
    ///
    /// # Panics
    ///
    /// Panics during [`Plugin::build`] if `T` is registered more than once.
    pub fn add_channel_message<T: Message>(mut self) -> Self {
        self.channel_registrations.push(register_channel::<T>);
        self
    }

    /// Enables the subscription subsystem.
    ///
    /// This installs [`crate::subscription::StdbSubscriptions`] as a Bevy
    /// resource so subscriptions can be queued at runtime from normal Bevy
    /// systems, for example with
    /// [`ReadStdbConnectedMessage`](crate::prelude::ReadStdbConnectedMessage).
    ///
    /// # Example
    ///
    /// ```ignore
    /// .with_subscriptions::<SubKey>()
    /// ```
    ///
    /// # Panics
    ///
    /// Panics if called more than once.
    pub fn with_subscriptions<K>(mut self) -> Self
    where
        K: Eq + Hash + Clone + Send + Sync + 'static,
        M::SubscriptionHandle: SubscriptionHandle + Send + Sync + 'static,
        C: DbConnection<Module = M>
            + DbContext<SubscriptionBuilder = SubscriptionBuilder<M>>
            + Send
            + Sync
            + 'static,
    {
        assert!(
            self.subscriptions_initializer.is_none(),
            "`with_subscriptions()` may only be called once"
        );

        self.subscriptions_initializer = Some(|app| {
            app.add_plugins(SubscriptionsPlugin::<K, C, M>::default());
        });

        self
    }

    /// Enables automatic reconnects with the given options.
    ///
    /// When reconnect is enabled, reconnect attempts use the most recently
    /// stored token. That token comes from either [`Self::with_token`] or a
    /// later runtime token update with `token: Some(...)`.
    ///
    /// On a successful reconnect, table callbacks are re-bound and queued
    /// subscriptions are re-applied automatically.
    ///
    /// # Example
    ///
    /// ```ignore
    /// use std::time::Duration;
    ///
    /// // Use defaults (1s initial delay, 1.5x backoff, 15s max, infinite retries):
    /// .with_reconnect(StdbReconnectOptions::default())
    ///
    /// // Or customize:
    /// .with_reconnect(StdbReconnectOptions {
    ///     initial_delay: Duration::from_secs(2),
    ///     max_attempts: 5,
    ///     backoff_factor: 2.0,
    ///     max_delay: Duration::from_secs(30),
    /// })
    /// ```
    ///
    /// # Panics
    ///
    /// Panics if called more than once.
    pub fn with_reconnect(mut self, reconnect_config: StdbReconnectOptions) -> Self {
        assert!(
            self.reconnect_options.is_none(),
            "`with_reconnect()` may only be called once"
        );
        self.reconnect_options = Some(reconnect_config);
        self
    }

    /// Lets the SDK resume a lost session in place, with exponential backoff between attempts.
    ///
    /// Unlike [`Self::with_reconnect`], which builds a new connection, a resumed session keeps the
    /// [`StdbConnection`](crate::prelude::StdbConnection) resource, its client cache, row
    /// callbacks and subscriptions, and the same identity. Progress is reported through
    /// [`StdbReconnectingMessage`](crate::prelude::StdbReconnectingMessage) and
    /// [`StdbReconnectedMessage`](crate::prelude::StdbReconnectedMessage) instead of disconnect
    /// and connect messages.
    ///
    /// The SDK resumes only a session that had connected, and stops on a close this client
    /// requested or a rejected token it cannot refresh. A
    /// [`StdbDisconnectedMessage`](crate::prelude::StdbDisconnectedMessage) then follows, which
    /// [`Self::with_reconnect`] can still retry with a new connection.
    ///
    /// When the retained token is about to expire or is rejected, the resume uses the newest token
    /// given to [`StdbCommands::set_token`](crate::prelude::StdbCommands::set_token) or a connect
    /// option, falling back to the token the server issued this session.
    ///
    /// The server still runs `client_disconnected` for the lost connection and
    /// `client_connected` for the resumed one.
    pub fn with_session_resume(mut self, options: AutomaticReconnectOptions) -> Self {
        assert!(
            self.session_resume.is_none(),
            "`with_session_resume()` may only be called once"
        );
        self.session_resume = Some(options);
        self
    }
}

impl<
    C: DbConnection<Module = M> + DbContext + Send + Sync + 'static,
    M: SpacetimeModule<DbConnection = C> + 'static,
> Plugin for StdbPlugin<C, M>
{
    /// Installs the configured `bevy_stdb` plugins and resources.
    ///
    /// Exactly one connection driver must be configured via
    /// [`StdbPlugin::with_background_driver`] or [`StdbPlugin::with_frame_driver`].
    ///
    /// # Panics
    ///
    /// Panics if any required configuration is missing:
    ///
    /// - database name
    /// - URI
    /// - connection driver
    fn build(&self, app: &mut App) {
        app.add_plugins(ChannelBridgePlugin {
            channel_registrations: self.channel_registrations.clone(),
        });

        app.configure_sets(
            PreUpdate,
            (
                StdbSet::Drive,
                StdbSet::Flush,
                StdbSet::StateSync,
                StdbSet::Connection,
                StdbSet::Subscriptions,
            )
                .chain(),
        );

        if let Some(reconnect_options) = self.reconnect_options.clone() {
            app.add_plugins(ReconnectPlugin::<C, M>::new(reconnect_options));
        }

        if let Some(init) = self.subscriptions_initializer {
            init(app);
        }

        app.add_plugins(StdbConnectionPlugin::<C, M> {
            database_name: self
                .database_name
                .clone()
                .expect("No database name set. Use with_database_name()"),
            uri: self.uri.clone().expect("No uri set. Use with_uri()"),
            token: self.token.clone(),
            eager_connection: self.eager_connection,
            driver: self.driver.clone().expect(
                "No connection driver set. Use with_background_driver() or with_frame_driver()",
            ),
            compression: self.compression.unwrap_or_default(),
            session_resume: self.session_resume,
        });

        app.add_plugins(self.table_registry.plugin());
    }
}
