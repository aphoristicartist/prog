//! Cache-management command family.

use crate::*;

#[derive(Serialize)]
struct CacheGetOutput {
    entry: prog_core::CacheEntryMeta,
    projection: prog_core::Projection,
}

/// Room for the budget reports and the page fields around the items.
const PAGE_OVERHEAD_BYTES: usize = 1_024;

/// Keep the leading items that fit the disclosure budget and point
/// `next_offset` at the first one left out. One item is always kept, so a page
/// makes progress; if that item alone is too large, the budget error says so.
fn end_page_at_budget<T: Serialize>(
    items: &mut Vec<T>,
    next_offset: &mut Option<usize>,
    offset: usize,
    max_envelope_bytes: usize,
) -> Result<()> {
    let budget = max_envelope_bytes.saturating_sub(PAGE_OVERHEAD_BYTES);
    let mut used = 0usize;
    let mut fits = 0usize;
    for item in items.iter() {
        used = used.saturating_add(serde_json::to_vec(item)?.len() + 1);
        if used > budget && fits > 0 {
            break;
        }
        fits += 1;
    }
    if fits < items.len() {
        items.truncate(fits);
        *next_offset = Some(offset + fits);
    }
    Ok(())
}

/// A page has room for this many records, or for all when there are fewer.
const RECORDS_PER_PAGE: usize = 8;

/// A capture remembers every changed file of its repository. Leave out the
/// last ones when the record would take more than `room`, and say how many.
fn shorten_workspace(record: &mut prog_core::ObservationRecord, room: usize) -> Result<()> {
    let mut used = serde_json::to_vec(record)?.len();
    let Some(workspace) = &mut record.workspace_state else {
        return Ok(());
    };
    let mut omitted = 0usize;
    while used > room
        && let Some(path) = workspace.dirty.pop()
    {
        used = used.saturating_sub(serde_json::to_vec(&path)?.len() + 1);
        omitted += 1;
    }
    if omitted > 0 {
        workspace
            .extra
            .insert("dirty_omitted".to_string(), json!(omitted));
    }
    Ok(())
}

pub(crate) fn cache_command(
    store: &Store,
    command: &CacheCommand,
    pretty: bool,
    ctx: &mut InvocationContext,
) -> Result<ExitCode> {
    match command {
        CacheCommand::List(args) => {
            let mut list = store.list_entries_page(args.offset, args.limit)?;
            end_page_at_budget(
                &mut list.entries,
                &mut list.next_offset,
                args.offset,
                ctx.max_envelope_bytes(),
            )?;
            write_success(&list, pretty, ctx)?;
            Ok(ExitCode::SUCCESS)
        }
        CacheCommand::Observations(args) => {
            let mut list = store.list_observations_page(args.offset, args.limit)?;
            let records = list.observations.len().clamp(1, RECORDS_PER_PAGE);
            let page = ctx.max_envelope_bytes().saturating_sub(PAGE_OVERHEAD_BYTES);
            for record in &mut list.observations {
                shorten_workspace(record, page / records)?;
            }
            end_page_at_budget(
                &mut list.observations,
                &mut list.next_offset,
                args.offset,
                ctx.max_envelope_bytes(),
            )?;
            write_success(&list, pretty, ctx)?;
            Ok(ExitCode::SUCCESS)
        }
        CacheCommand::Get(args) => {
            let entry = store
                .get_entry(&args.key)?
                .ok_or_else(|| CoreError::CacheMiss(args.key.clone()))?;
            let payload = store
                .get_payload(&entry.payload_hash)?
                .ok_or_else(|| CoreError::CacheMiss(args.key.clone()))?;
            let scoped = ScopedSlice::root(SliceRequest {
                path: None,
                limit: None,
                depth: None,
                fields: Vec::new(),
                omit: Vec::new(),
                extra: serde_json::Map::new(),
            })?;
            let projection = expand(&payload, &scoped, &PreviewPolicy::default())?;
            write_success(&CacheGetOutput { entry, projection }, pretty, ctx)?;
            Ok(ExitCode::SUCCESS)
        }
        CacheCommand::Purge(args) => {
            let selected = usize::from(args.all)
                + usize::from(args.expired)
                + usize::from(args.source.is_some())
                + usize::from(args.payload_budget_bytes.is_some());
            if selected != 1 {
                return Err(CoreError::BadArgs {
                    operation: "cache purge".to_string(),
                    reason: "pass exactly one of --all, --expired, --source <id>, or --payload-budget-bytes <bytes>".to_string(),
                });
            }
            let summary = if args.all {
                store.purge_all()?
            } else if args.expired {
                store.purge_expired(chrono::Utc::now())?
            } else if let Some(source) = &args.source {
                store.purge_source(source)?
            } else if let Some(max_payload_bytes) = args.payload_budget_bytes {
                write_success(
                    &store.enforce_payload_quota(max_payload_bytes)?,
                    pretty,
                    ctx,
                )?;
                return Ok(ExitCode::SUCCESS);
            } else {
                unreachable!("validated one cache purge selector")
            };
            write_success(&summary, pretty, ctx)?;
            Ok(ExitCode::SUCCESS)
        }
        CacheCommand::Retention(args) => {
            let changes = usize::from(args.max_payload_bytes.is_some())
                + usize::from(args.max_age_seconds.is_some())
                + usize::from(args.clear_max_payload_bytes)
                + usize::from(args.clear_max_age_seconds);
            if changes == 0 {
                write_success(&store.storage_budget()?, pretty, ctx)?;
                return Ok(ExitCode::SUCCESS);
            }
            let mut budget = store.storage_budget()?;
            budget.source = BudgetSource::StorePolicy;
            if let Some(max_payload_bytes) = args.max_payload_bytes {
                budget.max_payload_bytes = Some(max_payload_bytes);
            } else if args.clear_max_payload_bytes {
                budget.max_payload_bytes = None;
            }
            if let Some(max_age_seconds) = args.max_age_seconds {
                budget.max_age_seconds = Some(max_age_seconds);
            } else if args.clear_max_age_seconds {
                budget.max_age_seconds = None;
            }
            let summary = store.set_storage_budget(&budget)?;
            ctx.set_storage(summary.budget.clone());
            write_success(&summary, pretty, ctx)?;
            Ok(ExitCode::SUCCESS)
        }
    }
}
