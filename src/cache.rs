//! Cache module for guild channels.
//!
//! This module provides caching functionality for guild channels and roles using moka cache.
//! It includes four caches:
//! - [`GUILD_CHANNEL_LIST_CACHE`]: Caches the list of channels for each guild.
//! - [`GUILD_CHANNEL_CACHE`]: Caches individual guild channels.
//! - [`MISSING_CHANNEL_CACHE`]: Remembers channels that could not be found in a guild.
//! - [`GUILD_ROLE_CACHE`]: Caches the permissions of each role in a guild.
//!
//! The [`CacheArgs`] struct is used to retrieve channels from the cache or fetch them from the API if not found.

use anyhow::Context as _;
use moka::future::{Cache, CacheBuilder};
use moka::ops::compute::Op;
use std::collections::HashMap;
use std::sync::{LazyLock, Mutex, PoisonError};
use twilight_http::Client;
use twilight_model::channel::Channel;
use twilight_model::guild::Permissions;
use twilight_model::id::{
    Id,
    marker::{ChannelMarker, GuildMarker, RoleMarker},
};

/// Why a guild channel could not be resolved.
#[derive(thiserror::Error, Debug)]
pub enum ChannelLookupError {
    /// The channel is not in the guild as the bot sees it: it is hidden from the
    /// bot, has been deleted, belongs to another guild or never existed.
    #[error("Channel not found in guild")]
    NotFound,
    /// The lookup itself failed, e.g. a request to Discord.
    #[error(transparent)]
    Other(#[from] anyhow::Error),
}

/// Arguments for cache operations.
pub struct CacheArgs {
    /// The ID of the guild.
    pub guild_id: Id<GuildMarker>,
    /// The ID of the channel.
    pub channel_id: Id<ChannelMarker>,
}

/// Builds a cache with the shared tuning for the caches holding Discord data:
/// 500 entries, TTL 1 hour, TTI 1 hour.
///
/// The time-to-live is not just a memory bound: a cached [`Channel`] carries
/// the permission overwrites that decide whether a link may be expanded, so a
/// stale entry keeps authorizing against permissions that no longer exist.
/// [`invalidate_channel`] drops entries as soon as Discord reports a change, and
/// this bounds how long a change that never reached us — a missed event across a
/// gateway session it could not resume — can stay in effect.
fn bounded_cache<K, V>(name: &str) -> Cache<K, V>
where
    K: std::hash::Hash + Eq + Send + Sync + 'static,
    V: Clone + Send + Sync + 'static,
{
    CacheBuilder::new(500)
        .name(name)
        .time_to_idle(std::time::Duration::from_secs(3600))
        .time_to_live(std::time::Duration::from_secs(3600))
        .build()
}

/// Every channel of a guild, by ID.
pub type ChannelMap = HashMap<Id<ChannelMarker>, Channel>;

/// A channel as looked up within a specific guild.
pub type GuildChannelKey = (Id<GuildMarker>, Id<ChannelMarker>);

/// The base permissions of every role in a guild, by ID.
pub type RolePermissions = HashMap<Id<RoleMarker>, Permissions>;

/// Channel data together with the generation of its guild it was read under.
///
/// See [`GUILD_CHANNEL_GENERATIONS`] for why cached channels carry this.
#[derive(Clone)]
pub struct Stamped<V> {
    generation: u64,
    value: V,
}

impl<V> Stamped<V> {
    /// Returns `true` when no channel change in `guild_id` has been reported
    /// since this value was read.
    fn is_current(&self, guild_id: Id<GuildMarker>) -> bool {
        self.generation == channel_generation(guild_id)
    }
}

/// Cache for guild channel lists, mapping guild IDs to their channel lists.
pub static GUILD_CHANNEL_LIST_CACHE: LazyLock<Cache<Id<GuildMarker>, Stamped<ChannelMap>>> =
    LazyLock::new(|| bounded_cache("guild_channel_list_cache"));

/// Cache for individual guild channels, mapping channel IDs to their channel data.
pub static GUILD_CHANNEL_CACHE: LazyLock<Cache<Id<ChannelMarker>, Stamped<Channel>>> =
    LazyLock::new(|| bounded_cache("guild_channel_cache"));

/// How many channel changes Discord has reported for each guild.
///
/// Why not rely on dropping cache entries alone: a lookup already in flight
/// when a change is reported inserts what it read afterwards, and the cache
/// cannot tell that apart from fresh data. Cached channels instead record the
/// generation from before they were read, and only the current generation's
/// are served.
///
/// Why entries are never removed: a counter restarting from zero would make
/// data read under the earlier zero look current again.
static GUILD_CHANNEL_GENERATIONS: LazyLock<Mutex<HashMap<Id<GuildMarker>, u64>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn channel_generation(guild_id: Id<GuildMarker>) -> u64 {
    GUILD_CHANNEL_GENERATIONS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get(&guild_id)
        .copied()
        .unwrap_or_default()
}

fn advance_channel_generation(guild_id: Id<GuildMarker>) {
    *GUILD_CHANNEL_GENERATIONS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .entry(guild_id)
        .or_default() += 1;
}

/// Channels that were found neither in their guild's channel list nor among its
/// active threads, keyed by guild and channel.
///
/// Discord omits channels the bot cannot view from the guild channel list, so a
/// link into one is an expected miss. Without this, every such link would repeat
/// the active threads request that confirmed the miss.
///
/// Entries carry the guild's generation like the channel caches do, so any
/// reported channel change in the guild — `CHANNEL_UPDATE` granting the bot
/// access, or a new thread — makes them stale. The short TTL bounds what no event
/// reports, such as the bot gaining access through one of its roles.
pub static MISSING_CHANNEL_CACHE: LazyLock<Cache<GuildChannelKey, Stamped<()>>> =
    LazyLock::new(|| {
        CacheBuilder::new(500)
            .name("missing_channel_cache")
            .time_to_live(std::time::Duration::from_secs(300))
            .build()
    });

/// Cache for role permissions, mapping guild IDs to each role's base permissions.
pub static GUILD_ROLE_CACHE: LazyLock<Cache<Id<GuildMarker>, RolePermissions>> =
    LazyLock::new(|| bounded_cache("guild_role_cache"));

/// Returns `true` when a channel resolved from cache is really in `guild_id`.
fn belongs_to_guild(channel: &Channel, guild_id: Id<GuildMarker>) -> bool {
    channel.guild_id == Some(guild_id)
}

/// Drops every cached view of `channel_id`.
///
/// Both caches hold permission overwrites, and those decide whether a linked
/// channel may be expanded. Serving them after Discord has changed them means
/// authorizing against permissions that no longer exist — a channel made private
/// would keep being treated as public. Callers invoke this from the gateway
/// events that report such a change.
///
/// The whole guild's channel list goes too, not just the one entry: the list is a
/// single cached value holding every channel's overwrites, so there is no way to
/// replace one member of it.
///
/// The guild's generation advances before anything is dropped. That, not the
/// dropping, is what keeps data read before this call from being served again,
/// including what a lookup still in flight inserts afterwards.
pub async fn invalidate_channel(guild_id: Id<GuildMarker>, channel_id: Id<ChannelMarker>) {
    advance_channel_generation(guild_id);
    GUILD_CHANNEL_CACHE.invalidate(&channel_id).await;
    GUILD_CHANNEL_LIST_CACHE.invalidate(&guild_id).await;
    MISSING_CHANNEL_CACHE
        .invalidate(&(guild_id, channel_id))
        .await;
    tracing::debug!(%guild_id, %channel_id, "invalidated channel caches");
}

/// Returns the base permissions of every role in `guild_id`, from cache or the
/// Discord API.
///
/// These are the other input of the visibility check besides the permission
/// overwrites, so they are bounded by the same TTL and dropped by
/// [`invalidate_guild_roles`] when Discord reports a change.
#[tracing::instrument(skip_all, fields(%guild_id))]
pub async fn role_permissions(
    http: &Client,
    guild_id: Id<GuildMarker>,
) -> anyhow::Result<RolePermissions> {
    GUILD_ROLE_CACHE
        .try_get_with(guild_id, async {
            tracing::debug!("fetching roles from Discord API");
            let roles = http.roles(guild_id).await?.models().await?;
            anyhow::Ok(
                roles
                    .into_iter()
                    .map(|role| (role.id, role.permissions))
                    .collect(),
            )
        })
        .await
        .map_err(|e| anyhow::anyhow!("Failed to get roles: {e}"))
}

/// Drops the cached role permissions of `guild_id`.
///
/// A role whose permissions changed would otherwise keep deciding visibility
/// with what it used to be allowed, just as a stale overwrite would (see
/// [`invalidate_channel`]). Callers invoke this from the role events and from
/// `GUILD_CREATE`, which is what a guild looks like again after a reconnect
/// that may have missed role events.
pub async fn invalidate_guild_roles(guild_id: Id<GuildMarker>) {
    GUILD_ROLE_CACHE.invalidate(&guild_id).await;
    tracing::debug!(%guild_id, "invalidated role cache");
}

impl CacheArgs {
    /// Retrieves a guild channel from cache or fetches it from the API.
    ///
    /// The returned channel is always in [`Self::guild_id`]. [`GUILD_CHANNEL_CACHE`]
    /// is keyed by channel id alone, so a hit is verified against the requested
    /// guild before it is returned; the remaining steps are already scoped to the
    /// guild.
    ///
    /// The result is only as fresh as the cache. [`invalidate_channel`] drops
    /// entries when Discord reports a change and nothing survives the hour
    /// regardless, but permission overwrites read from here can still lag a change
    /// whose event never reached the bot.
    ///
    /// The lookup order is:
    /// 1. Individual channel cache
    /// 2. Guild channel list (cached, or fetched from the Discord API)
    /// 3. A recorded miss in [`MISSING_CHANNEL_CACHE`]
    /// 4. The guild's active threads, fetched from the Discord API
    ///
    /// A channel found in none of these is [`ChannelLookupError::NotFound`], and
    /// the miss is recorded so the next lookup stops at step 3.
    #[tracing::instrument(
        skip(self, http),
        fields(guild_id = %self.guild_id, channel_id = %self.channel_id)
    )]
    pub async fn get(&self, http: &Client) -> Result<Channel, ChannelLookupError> {
        if let Some(channel) = self.cached().await? {
            tracing::debug!("channel cache hit");
            return Ok(channel);
        }
        tracing::debug!("channel cache miss");

        let channel_list = self.channel_list(http).await?;

        let channel = match channel_list.value.get(&self.channel_id).cloned() {
            Some(c) => c,
            None => {
                if self.known_missing().await {
                    tracing::debug!("channel recorded as missing from guild");
                    return Err(ChannelLookupError::NotFound);
                }
                // Not in the channel list — it may be an active thread,
                // which is not returned by the guild channels endpoint.
                tracing::debug!("channel not in list, searching active threads");
                let data = http
                    .active_threads(self.guild_id)
                    .await
                    .context("Failed to get active threads")?
                    .model()
                    .await
                    .context("Failed to get active threads")?;
                match data.threads.into_iter().find(|t| t.id == self.channel_id) {
                    Some(thread) => thread,
                    None => {
                        tracing::debug!("channel not found in guild or active threads");
                        self.record_missing(channel_list.generation).await;
                        return Err(ChannelLookupError::NotFound);
                    }
                }
            }
        };

        // Why not the current generation: the channel is no newer than the list
        // it was resolved alongside, and a change reported since that list was
        // read must leave this entry stale even though it is inserted later.
        GUILD_CHANNEL_CACHE
            .insert(
                self.channel_id,
                Stamped {
                    generation: channel_list.generation,
                    value: channel.clone(),
                },
            )
            .await;
        tracing::trace!("inserted channel into cache");
        Ok(channel)
    }

    /// Returns the cached channel, or `None` when nothing is cached for it or
    /// what is cached was read before the latest channel change in the guild.
    async fn cached(&self) -> Result<Option<Channel>, ChannelLookupError> {
        let Some(cached) = GUILD_CHANNEL_CACHE.get(&self.channel_id).await else {
            return Ok(None);
        };
        // Channel ids are globally unique snowflakes, so a hit for another
        // guild is not a stale entry to refresh — the caller asked for a
        // channel that is not in the guild it named. Refuse rather than
        // return it: the result feeds visibility checks whose role data is
        // guild-local and would silently compare against the wrong guild.
        if !belongs_to_guild(&cached.value, self.guild_id) {
            tracing::warn!(
                cached_guild_id = ?cached.value.guild_id,
                "channel cache hit belongs to another guild"
            );
            return Err(ChannelLookupError::NotFound);
        }
        if !cached.is_current(self.guild_id) {
            tracing::debug!("cached channel predates a reported channel change");
            return Ok(None);
        }
        Ok(Some(cached.value))
    }

    /// Returns `true` when this channel was recorded as missing from the guild
    /// and no channel change in the guild has been reported since.
    async fn known_missing(&self) -> bool {
        MISSING_CHANNEL_CACHE
            .get(&(self.guild_id, self.channel_id))
            .await
            .is_some_and(|miss| miss.is_current(self.guild_id))
    }

    /// Records this channel as missing from the guild.
    ///
    /// Why `generation` is passed in rather than read now: the miss is no newer
    /// than the channel list that lacked the channel, and a change reported since
    /// that list was read must leave the record stale.
    async fn record_missing(&self, generation: u64) {
        MISSING_CHANNEL_CACHE
            .insert(
                (self.guild_id, self.channel_id),
                Stamped {
                    generation,
                    value: (),
                },
            )
            .await;
    }

    /// Returns the guild's channel list from cache, or from the Discord API when
    /// none is cached or the cached one predates a reported channel change.
    async fn channel_list(&self, http: &Client) -> anyhow::Result<Stamped<ChannelMap>> {
        // Lookups on the same key run one at a time, so concurrent misses from
        // `join_all`-ed link expansions wait for the first fetch and find its
        // result current instead of each firing an identical `channels` request.
        GUILD_CHANNEL_LIST_CACHE
            .entry(self.guild_id)
            .and_try_compute_with(|cached| async move {
                if cached.is_some_and(|entry| entry.value().is_current(self.guild_id)) {
                    return anyhow::Ok(Op::Nop);
                }
                let generation = channel_generation(self.guild_id);
                let channels = self.get_channel_list_from_api(http).await?;
                anyhow::Ok(Op::Put(Stamped {
                    generation,
                    value: channels,
                }))
            })
            .await?
            .into_entry()
            .map(|entry| entry.into_value())
            .context("Failed to get channel list")
    }

    /// Fetches the channel list from the Discord API.
    ///
    /// [`Self::channel_list`] stamps the result and inserts it into
    /// [`GUILD_CHANNEL_LIST_CACHE`], so this does not touch the cache itself.
    #[tracing::instrument(skip(self, http), fields(guild_id = %self.guild_id))]
    async fn get_channel_list_from_api(&self, http: &Client) -> anyhow::Result<ChannelMap> {
        tracing::debug!("fetching channel list from Discord API");
        let started = std::time::Instant::now();
        let channels: HashMap<_, _> = http
            .guild_channels(self.guild_id)
            .await
            .context("Failed to get channel list")?
            .models()
            .await
            .context("Failed to get channel list")?
            .into_iter()
            .map(|channel| (channel.id, channel))
            .collect();

        tracing::debug!(
            channels = channels.len(),
            elapsed_ms = started.elapsed().as_millis(),
            "fetched channel list from Discord API"
        );

        Ok(channels)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // `Channel` has no `Default` and dozens of fields, so build it from JSON.
    fn channel_in(guild_id: Id<GuildMarker>) -> Channel {
        serde_json::from_value(serde_json::json!({
            "id": "1",
            "type": 0,
            "guild_id": guild_id.to_string(),
        }))
        .unwrap()
    }

    // Stamps `value` as if it had just been read from Discord.
    fn read_now<V>(guild_id: Id<GuildMarker>, value: V) -> Stamped<V> {
        Stamped {
            generation: channel_generation(guild_id),
            value,
        }
    }

    #[test]
    fn channel_from_the_requested_guild_is_accepted() {
        let guild = Id::new(1);
        assert!(belongs_to_guild(&channel_in(guild), guild));
    }

    #[test]
    fn channel_from_another_guild_is_rejected() {
        assert!(!belongs_to_guild(&channel_in(Id::new(2)), Id::new(1)));
    }

    // The caches are process-wide statics, so each async test claims ids of its
    // own rather than relying on ordering or isolation between tests.

    #[tokio::test]
    async fn invalidating_drops_the_individual_channel() {
        let guild = Id::new(900);
        let channel = Id::new(901);
        GUILD_CHANNEL_CACHE
            .insert(channel, read_now(guild, channel_in(guild)))
            .await;

        invalidate_channel(guild, channel).await;

        assert!(GUILD_CHANNEL_CACHE.get(&channel).await.is_none());
    }

    #[tokio::test]
    async fn invalidating_drops_the_whole_guild_channel_list() {
        let guild = Id::new(910);
        let channel = Id::new(911);
        let other = Id::new(912);
        // The list is one cached value covering every channel in the guild, so a
        // change to one of them has to discard all of it.
        let mut list = HashMap::new();
        list.insert(channel, channel_in(guild));
        list.insert(other, channel_in(guild));
        GUILD_CHANNEL_LIST_CACHE
            .insert(guild, read_now(guild, list))
            .await;

        invalidate_channel(guild, channel).await;

        assert!(GUILD_CHANNEL_LIST_CACHE.get(&guild).await.is_none());
    }

    #[tokio::test]
    async fn invalidating_leaves_other_guilds_alone() {
        let target = Id::new(920);
        let bystander = Id::new(921);
        let bystander_channel = Id::new(922);
        GUILD_CHANNEL_LIST_CACHE
            .insert(bystander, read_now(bystander, HashMap::new()))
            .await;
        GUILD_CHANNEL_CACHE
            .insert(
                bystander_channel,
                read_now(bystander, channel_in(bystander)),
            )
            .await;

        invalidate_channel(target, Id::new(923)).await;

        assert!(GUILD_CHANNEL_LIST_CACHE.get(&bystander).await.is_some());
        assert!(GUILD_CHANNEL_CACHE.get(&bystander_channel).await.is_some());
    }

    #[tokio::test]
    async fn channel_read_before_invalidation_is_not_served_even_if_cached_after_it() {
        let guild = Id::new(940);
        let channel = Id::new(941);
        let read_before = read_now(guild, channel_in(guild));

        invalidate_channel(guild, channel).await;
        // A lookup in flight across the invalidation inserts once it is over.
        GUILD_CHANNEL_CACHE.insert(channel, read_before).await;

        let lookup = CacheArgs {
            guild_id: guild,
            channel_id: channel,
        };
        assert!(lookup.cached().await.unwrap().is_none());
    }

    #[tokio::test]
    async fn channel_read_after_invalidation_is_served() {
        let guild = Id::new(950);
        let channel = Id::new(951);

        invalidate_channel(guild, channel).await;
        GUILD_CHANNEL_CACHE
            .insert(channel, read_now(guild, channel_in(guild)))
            .await;

        let lookup = CacheArgs {
            guild_id: guild,
            channel_id: channel,
        };
        assert!(lookup.cached().await.unwrap().is_some());
    }

    #[tokio::test]
    async fn channel_list_read_before_invalidation_is_not_current() {
        let guild = Id::new(960);
        let read_before = read_now(guild, ChannelMap::new());

        invalidate_channel(guild, Id::new(961)).await;

        assert!(!read_before.is_current(guild));
    }

    #[tokio::test]
    async fn invalidating_keeps_other_guilds_reads_current() {
        let target = Id::new(970);
        let bystander = Id::new(971);
        let bystander_list = read_now(bystander, ChannelMap::new());

        invalidate_channel(target, Id::new(972)).await;

        assert!(bystander_list.is_current(bystander));
    }

    #[tokio::test]
    async fn recorded_miss_is_known_until_a_channel_change_in_the_guild() {
        let lookup = CacheArgs {
            guild_id: Id::new(980),
            channel_id: Id::new(981),
        };
        assert!(!lookup.known_missing().await);

        lookup
            .record_missing(channel_generation(lookup.guild_id))
            .await;
        assert!(lookup.known_missing().await);

        // Any change in the guild may be the bot gaining access to the channel.
        invalidate_channel(lookup.guild_id, Id::new(982)).await;
        assert!(!lookup.known_missing().await);
    }

    #[tokio::test]
    async fn miss_against_a_list_read_before_invalidation_is_not_known() {
        let lookup = CacheArgs {
            guild_id: Id::new(985),
            channel_id: Id::new(986),
        };
        let list_generation = channel_generation(lookup.guild_id);

        invalidate_channel(lookup.guild_id, lookup.channel_id).await;
        // The active threads request confirming the miss finishes afterwards.
        lookup.record_missing(list_generation).await;

        assert!(!lookup.known_missing().await);
    }

    #[tokio::test]
    async fn invalidating_drops_the_recorded_miss() {
        let guild = Id::new(990);
        let channel = Id::new(991);
        let lookup = CacheArgs {
            guild_id: guild,
            channel_id: channel,
        };
        lookup.record_missing(channel_generation(guild)).await;

        invalidate_channel(guild, channel).await;

        assert!(MISSING_CHANNEL_CACHE.get(&(guild, channel)).await.is_none());
    }

    #[tokio::test]
    async fn recorded_miss_is_scoped_to_its_guild() {
        let channel = Id::new(996);
        let missing_from = CacheArgs {
            guild_id: Id::new(995),
            channel_id: channel,
        };
        missing_from
            .record_missing(channel_generation(missing_from.guild_id))
            .await;

        let other_guild = CacheArgs {
            guild_id: Id::new(997),
            channel_id: channel,
        };
        assert!(!other_guild.known_missing().await);
    }

    #[tokio::test]
    async fn cached_channel_of_another_guild_is_not_found() {
        let owner = Id::new(1000);
        let channel = Id::new(1001);
        GUILD_CHANNEL_CACHE
            .insert(channel, read_now(owner, channel_in(owner)))
            .await;

        let lookup = CacheArgs {
            guild_id: Id::new(1002),
            channel_id: channel,
        };
        assert!(matches!(
            lookup.cached().await,
            Err(ChannelLookupError::NotFound)
        ));
    }

    #[test]
    fn channel_without_guild_is_rejected() {
        let channel: Channel =
            serde_json::from_value(serde_json::json!({"id": "1", "type": 1})).unwrap();
        assert!(!belongs_to_guild(&channel, Id::new(1)));
    }

    #[tokio::test]
    async fn invalidating_guild_roles_drops_only_that_guild() {
        let target = Id::new(930);
        let bystander = Id::new(931);
        GUILD_ROLE_CACHE.insert(target, HashMap::new()).await;
        GUILD_ROLE_CACHE.insert(bystander, HashMap::new()).await;

        invalidate_guild_roles(target).await;

        assert!(GUILD_ROLE_CACHE.get(&target).await.is_none());
        assert!(GUILD_ROLE_CACHE.get(&bystander).await.is_some());
    }
}
