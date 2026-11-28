use std::{
    sync::atomic::{AtomicI64, Ordering},
    time::Duration,
};

use sqlx::{Connection, PgConnection, PgPool};

use crate::config::Config;
use crate::db::queries::state;
use crate::lcd::LcdClient;

use super::{
    asset_code_id_freeze, block_indexer, book_snapshot, community_tokens,
    fee_discount_registry_health, oracle, pair_discovery, reorg_alert, trader_tracker,
    venus_vfdusd, volume_aggregator,
};
use crate::indexer::fee_discount_registry_health::FeeDiscountRegistryHealth;

use super::lifecycle::IndexerHealth;
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;

type BoxError = Box<dyn std::error::Error + Send + Sync>;

const LEADERSHIP_INTERVAL: Duration = Duration::from_millis(500);
const LEADERSHIP_CONNECT_BUDGET: Duration = Duration::from_secs(5);

enum SessionEnd {
    Finished(Result<(), BoxError>),
    LostLeadership,
}

pub async fn run_indexer(
    pool: PgPool,
    lcd: LcdClient,
    config: Config,
    cancel: tokio_util::sync::CancellationToken,
    oracle_prices: oracle::OraclePriceHandles,
    venus_vfdusd: venus_vfdusd::SharedVenusVfdusd,
    fee_discount_registry_health: FeeDiscountRegistryHealth,
) -> Result<(), BoxError> {
    run_indexer_with_health(
        pool,
        lcd,
        config,
        cancel,
        oracle_prices,
        venus_vfdusd,
        fee_discount_registry_health,
        IndexerHealth::default(),
    )
    .await
}

pub async fn run_indexer_with_health(
    pool: PgPool,
    lcd: LcdClient,
    config: Config,
    cancel: CancellationToken,
    oracle_prices: oracle::OraclePriceHandles,
    venus_vfdusd: venus_vfdusd::SharedVenusVfdusd,
    fee_discount_registry_health: FeeDiscountRegistryHealth,
    health: IndexerHealth,
) -> Result<(), BoxError> {
    use block_indexer::BlockIndexError;

    let result = async {
        let mut initialized = false;
        while let Some(mut lock_conn) =
            acquire_leadership(&config.database_url, &cancel, &health).await?
        {
            let worker_cancel = cancel.child_token();
            let mut workers = JoinSet::new();
            let writing_height = AtomicI64::new(0);
            let end = tokio::select! {
                biased;
                _ = worker_cancel.cancelled() => SessionEnd::Finished(Ok(())),
                _ = watch_leadership(&mut lock_conn, &health) => SessionEnd::LostLeadership,
                result = run_indexer_inner(pool.clone(), lcd.clone(), config.clone(),
                    worker_cancel.clone(), oracle_prices.clone(), venus_vfdusd.clone(),
                    fee_discount_registry_health.clone(), &health, &mut workers, &mut initialized,
                    &writing_height) => SessionEnd::Finished(result),
            };

            let height = writing_height.load(Ordering::Relaxed);
            let outcome = match end {
                SessionEnd::LostLeadership if height > 0 => {
                    health.halt("leadership_lost_during_write");
                    Some(Err(
                        BlockIndexError::LeadershipLostDuringWrite { height }.into()
                    ))
                }
                SessionEnd::LostLeadership => None,
                SessionEnd::Finished(Err(ref error))
                    if matches!(
                        error.downcast_ref::<BlockIndexError>(),
                        Some(BlockIndexError::PrewriteDatabase { .. })
                    ) =>
                {
                    None
                }
                SessionEnd::Finished(result) => Some(result),
            };
            if outcome.is_none() {
                health.recovering_leadership();
            }
            worker_cancel.cancel();
            workers.shutdown().await;

            if let Some(BlockIndexError::LeadershipLostDuringWrite { height }) = outcome
                .as_ref()
                .and_then(|result| result.as_ref().err())
                .and_then(|error| error.downcast_ref::<BlockIndexError>())
            {
                // Reuse the permanent replay refusal when the pool is reachable.
                // The lost session may already be gone, so never auto-replay this height.
                block_indexer::quarantine_interrupted_write(&pool, *height).await;
            }
            drop(lock_conn);

            if let Some(result) = outcome {
                return result;
            }
            tracing::warn!("Indexer leadership unavailable before block writes; reacquiring");
            tokio::select! {
                biased;
                _ = cancel.cancelled() => break,
                _ = tokio::time::sleep(LEADERSHIP_INTERVAL) => {},
            }
        }
        Ok(())
    }
    .await;
    if let Err(error) = &result {
        let reason = match error.downcast_ref::<BlockIndexError>() {
            Some(BlockIndexError::ReorgDetected { .. }) => "reorg",
            Some(BlockIndexError::LeadershipLostDuringWrite { .. }) => {
                "leadership_lost_during_write"
            }
            Some(_) => "block_integrity_failure",
            None => "indexing_failure",
        };
        health.halt(reason);
    } else {
        health.stopped();
    }
    result
}

fn spawn_worker<F>(
    workers: &mut JoinSet<()>,
    cancel: &CancellationToken,
    health: &IndexerHealth,
    worker: F,
) where
    F: std::future::Future<Output = ()> + Send + 'static,
{
    let cancel = cancel.clone();
    let halted = health.halt_token();
    workers.spawn(async move {
        tokio::select! {
            biased;
            _ = cancel.cancelled() => {},
            _ = halted.cancelled() => {},
            _ = worker => {},
        }
    });
}

async fn acquire_leadership(
    database_url: &str,
    cancel: &CancellationToken,
    health: &IndexerHealth,
) -> Result<Option<PgConnection>, sqlx::Error> {
    // Dedicated sessions release the lock when dropped, unlike pool checkouts.
    let mut connection = None;
    let mut last_wait_log = None;
    loop {
        let attempt = async {
            let conn = match connection.as_mut() {
                Some(conn) => conn,
                None => connection.insert(PgConnection::connect(database_url).await?),
            };
            state::try_acquire_poller_lock(conn).await
        };
        let result = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Ok(None),
            result = tokio::time::timeout(LEADERSHIP_CONNECT_BUDGET, attempt) => result,
        };
        match result {
            Ok(Ok(true)) => {
                tracing::info!("Acquired indexer poller advisory lock");
                return Ok(connection);
            }
            Ok(Ok(false)) => {
                if last_wait_log.is_none_or(|last: std::time::Instant| {
                    last.elapsed() >= Duration::from_secs(10)
                }) {
                    tracing::warn!(
                        "Another indexer holds the poller lock; waiting (overlapping deploy?)"
                    );
                    last_wait_log = Some(std::time::Instant::now());
                }
            }
            Ok(Err(error)) if !block_indexer::connection_unavailable(&error) => return Err(error),
            _ => {
                health.recovering_leadership();
                connection = None;
            }
        }
        tokio::select! {
            biased;
            _ = cancel.cancelled() => return Ok(None),
            _ = tokio::time::sleep(LEADERSHIP_INTERVAL) => {},
        }
    }
}

async fn watch_leadership(connection: &mut PgConnection, health: &IndexerHealth) {
    loop {
        tokio::time::sleep(LEADERSHIP_INTERVAL).await;
        if !matches!(
            tokio::time::timeout(
                LEADERSHIP_INTERVAL,
                sqlx::query("SELECT 1").execute(&mut *connection)
            )
            .await,
            Ok(Ok(_))
        ) {
            // An integrity failure already owns the terminal outcome and may
            // still be recording its durable error. Let it finish.
            if health.halt_token().is_cancelled() {
                std::future::pending::<()>().await;
            }
            return;
        }
    }
}

async fn run_indexer_inner(
    pool: PgPool,
    lcd: LcdClient,
    config: Config,
    cancel: CancellationToken,
    oracle_prices: oracle::OraclePriceHandles,
    venus_vfdusd: venus_vfdusd::SharedVenusVfdusd,
    fee_discount_registry_health: FeeDiscountRegistryHealth,
    health: &IndexerHealth,
    workers: &mut JoinSet<()>,
    initialized: &mut bool,
    writing_height: &AtomicI64,
) -> Result<(), BoxError> {
    if !*initialized {
        tracing::info!("Starting pair discovery from factory...");
        if let Err(e) = pair_discovery::sync_all_pairs(&pool, &lcd, &config.factory_address).await {
            tracing::error!("Initial pair sync failed: {}", e);
        }

        // Heal swap_amm hops dropped by UNIQUE (tx_hash, source, ordinal) before first
        // rollup (GitLab #1269). Replay cannot: trade_exists skips swap insert.
        if let Err(e) =
            crate::db::queries::protocol_fees::backfill_missing_swap_amm_fees(&pool).await
        {
            tracing::error!("swap_amm hop fee backfill failed: {e}");
        }

        if let Err(e) =
            crate::db::queries::traders::heal_trader_lifetime_from_swaps_if_needed(&pool).await
        {
            tracing::error!("trader lifetime heal failed: {e}");
        }

        // Token + trader windows too — do not wait for the 5 min loop (GitLab #577 **D5**).
        volume_aggregator::refresh_all_volume_windows(&pool, true).await;

        // Heal leftover 18-dec undercounts after NUMERIC(38,18) overflow (#676).
        if let Err(e) =
            super::position_tracker::repair_positions_if_trade_count_mismatch(&pool).await
        {
            tracing::error!("trader_positions rebuild failed: {e}");
        }

        *initialized = true;
    }

    let vol_pool = pool.clone();
    spawn_worker(workers, &cancel, health, async move {
        volume_aggregator::run_volume_refresh_loop(vol_pool).await;
    });

    let tier_pool = pool.clone();
    let tier_lcd = lcd.clone();
    let fee_addr = config.fee_discount_address.clone();
    let tier_reconcile_secs = config.tier_sync_reconcile_interval_secs;
    spawn_worker(workers, &cancel, health, async move {
        trader_tracker::run_tier_reconcile_loop(tier_pool, tier_lcd, fee_addr, tier_reconcile_secs)
            .await;
    });

    if let Some(fee_addr) = config
        .fee_discount_address
        .clone()
        .filter(|a| !a.is_empty())
    {
        let probe_lcd = lcd.clone();
        let probe_health = fee_discount_registry_health.clone();
        let probe_cancel = cancel.clone();
        spawn_worker(workers, &cancel, health, async move {
            fee_discount_registry_health::run_fee_discount_registry_probe_loop(
                probe_lcd,
                fee_addr,
                probe_health,
                probe_cancel,
            )
            .await;
        });
    }

    {
        let freeze_pool = pool.clone();
        let freeze_lcd = lcd.clone();
        let freeze_factory = config.factory_address.clone();
        let freeze_cancel = cancel.clone();
        spawn_worker(workers, &cancel, health, async move {
            asset_code_id_freeze::run_code_id_freeze_probe_loop(
                freeze_pool,
                freeze_lcd,
                freeze_factory,
                freeze_cancel,
            )
            .await;
        });
    }

    {
        let tax_pool = pool.clone();
        let tax_lcd = lcd.clone();
        let tax_cfg = config.clone();
        let tax_cancel = cancel.clone();
        spawn_worker(workers, &cancel, health, async move {
            community_tokens::run_probe_loop(tax_pool, tax_lcd, tax_cfg, tax_cancel).await;
        });
    }

    let oracle_pool = pool.clone();
    let oracle_interval = config.oracle_poll_interval_ms;
    let oracle_handles = oracle_prices.clone();
    spawn_worker(workers, &cancel, health, async move {
        oracle::run_oracle_loop(oracle_pool, oracle_interval, oracle_handles).await;
    });

    let venus_pool = pool.clone();
    let venus_cfg = venus_vfdusd::VenusPollerConfig::from_indexer_config(&config);
    let venus_handle = venus_vfdusd.clone();
    spawn_worker(workers, &cancel, health, async move {
        venus_vfdusd::run_venus_vfdusd_loop(venus_pool, venus_cfg, venus_handle).await;
    });
    let ustc_price = oracle_prices.ustc.clone();

    if let Some(mapper) = config.wrap_mapper_address.clone().filter(|a| !a.is_empty()) {
        let backing_pool = pool.clone();
        let backing_lcd = lcd.clone();
        let backing_cancel = cancel.clone();
        spawn_worker(workers, &cancel, health, async move {
            let mut interval = tokio::time::interval(Duration::from_secs(60));
            loop {
                tokio::select! {
                    _ = backing_cancel.cancelled() => break,
                    _ = interval.tick() => {
                        if super::listing_principal::refresh_custody(&backing_pool, &backing_lcd, &mapper).await.is_err() {
                            tracing::warn!(event_kind="listing_principal", "Mapper backing refresh unavailable");
                        }
                    }
                }
            }
        });
    }

    let reference_signal = std::sync::Arc::new(tokio::sync::Notify::new());
    let pool_reference_signal = reference_signal.clone();
    let snapshot_pool = pool.clone();
    let snapshot_lcd = lcd.clone();
    let snapshot_interval = config.book_snapshot_interval_ms;
    spawn_worker(workers, &cancel, health, async move {
        book_snapshot::run_book_snapshot_loop_with_reference_signal(
            snapshot_pool,
            snapshot_lcd,
            snapshot_interval,
            Some(pool_reference_signal),
        )
        .await;
    });

    let hub_cfg = crate::indexer::hub_usd::HubUsdConfig::from_indexer_config(&config);
    let hub_pool = pool.clone();
    let hub_ustc = oracle_prices.ustc.clone();
    let hub_lunc = oracle_prices.lunc.clone();
    let hub_interval = std::time::Duration::from_millis(snapshot_interval.clamp(1_000, 5_000));
    spawn_worker(workers, &cancel, health, async move {
        crate::db::queries::hub_prices::run_hub_usd_refresh_loop_with_signal(
            hub_pool,
            hub_cfg,
            hub_ustc,
            hub_lunc,
            hub_interval,
            Some(reference_signal),
        )
        .await;
    });

    let mut last_indexed = state::get_last_indexed_height(&pool)
        .await
        .map_err(|error| {
            block_indexer::prewrite_state_error(health.snapshot().checkpoint_height, error)
        })?;
    if last_indexed == 0 {
        if let Some(start) = config.start_block {
            last_indexed = start.saturating_sub(1);
            tracing::info!(
                "Using start_block config, beginning at height {}",
                last_indexed + 1
            );
        }
    }
    tracing::info!("Indexer starting from height {}", last_indexed + 1);

    loop {
        if cancel.is_cancelled() {
            tracing::info!("Indexer shutting down gracefully");
            break;
        }

        let latest = match block_indexer::retry_availability(
            &cancel,
            health,
            Some(last_indexed.saturating_add(1)),
            Duration::from_millis(config.poll_interval_ms),
            || async {
                lcd.get_latest_block_height().await.map_err(|source| {
                    block_indexer::BlockIndexError::Lcd {
                        height: last_indexed,
                        source,
                    }
                })
            },
        )
        .await
        {
            Ok(h) => h,
            Err(block_indexer::BlockIndexError::Cancelled) => return Ok(()),
            Err(e) => return Err(e.into()),
        };

        health.progress(last_indexed, latest);

        if last_indexed >= latest {
            tokio::select! {
                _ = tokio::time::sleep(Duration::from_millis(config.poll_interval_ms)) => {},
                _ = cancel.cancelled() => {
                    tracing::info!("Indexer shutting down gracefully");
                    break;
                }
            }
            continue;
        }

        for height in (last_indexed + 1)..=latest {
            if cancel.is_cancelled() {
                tracing::info!("Indexer shutting down gracefully (mid-catchup)");
                return Ok(());
            }

            match block_indexer::retry_availability(
                &cancel,
                health,
                Some(height),
                Duration::from_millis(config.poll_interval_ms),
                || block_indexer::verify_checkpoint_unchanged(&lcd, &pool, last_indexed),
            )
            .await
            {
                Ok(block_indexer::CheckpointVerify::Unchanged) => {}
                Ok(block_indexer::CheckpointVerify::Resync { db_height }) => {
                    tracing::warn!(
                        last_indexed,
                        db_height,
                        "Adopting database checkpoint and restarting catch-up"
                    );
                    last_indexed = db_height;
                    break;
                }
                Err(block_indexer::BlockIndexError::Cancelled) => return Ok(()),
                Err(e) => {
                    if let block_indexer::BlockIndexError::ReorgDetected {
                        height,
                        stored,
                        canonical,
                    } = &e
                    {
                        health.halt("reorg");
                        reorg_alert::emit_reorg_halt(&reorg_alert::ReorgHaltDetails::new(
                            *height,
                            stored.clone(),
                            canonical.clone(),
                        ))
                        .await;
                    }
                    return Err(e.into());
                }
            }

            match block_indexer::index_block_while_leader(
                &pool,
                &lcd,
                &config,
                height,
                &ustc_price,
                &cancel,
                health,
                writing_height,
            )
            .await
            {
                Ok(_meta) => {
                    last_indexed = height;
                    health.progress(last_indexed, latest);
                    if height % 100 == 0 {
                        tracing::info!(height, latest, discovery = ?lcd.pair_discovery_counters(), "Indexed block");
                    }
                }
                Err(block_indexer::BlockIndexError::Cancelled) => return Ok(()),
                Err(block_indexer::BlockIndexError::ReorgDetected {
                    height: reorg_height,
                    stored,
                    canonical,
                }) => {
                    health.halt("reorg");
                    reorg_alert::emit_reorg_halt(&reorg_alert::ReorgHaltDetails::new(
                        reorg_height,
                        stored.clone(),
                        canonical.clone(),
                    ))
                    .await;
                    return Err(block_indexer::BlockIndexError::ReorgDetected {
                        height: reorg_height,
                        stored,
                        canonical,
                    }
                    .into());
                }
                Err(block_indexer::BlockIndexError::MaxRetriesExceeded { height, attempts }) => {
                    tracing::error!(
                        height,
                        attempts,
                        "Block indexing halted; cursor unchanged at {}",
                        last_indexed
                    );
                    return Err(block_indexer::BlockIndexError::MaxRetriesExceeded {
                        height,
                        attempts,
                    }
                    .into());
                }
                Err(e) => return Err(e.into()),
            }
        }

        if last_indexed >= latest {
            tokio::select! {
                _ = tokio::time::sleep(Duration::from_millis(config.poll_interval_ms)) => {},
                _ = cancel.cancelled() => {
                    tracing::info!("Indexer shutting down gracefully");
                    break;
                }
            }
        }
    }

    Ok(())
}
