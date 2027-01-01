//! Objects that a copy can't carry, since only their own code reaches part of
//! what they hold.

use futures::{StreamExt as _, TryStreamExt as _};

use super::class::Class;
use super::list::namespace_root;
use super::run::{Copy, Ended};
use crate::layout::facets::has_facets;

/// How many objects are looked at together.
const CONCURRENCY: usize = 8;

/// How many objects are looked at before the copier's age is.
const BATCH: usize = 1000;

/// Refuses the copy if one of the class's objects `ids` has a facet, or a log
/// that can't be read. Call it once [`Copy::open`] has stopped the App, and
/// before anything is sent or written. The copier itself can't tell.
pub(super) async fn refuse_facets(
    copy: &mut Copy,
    class: &Class,
    ids: &[String],
) -> Result<(), Ended> {
    let supervisor = copy.supervisor();
    let credentials = supervisor.storage.credentials();
    let bucket = credentials.prefix_bucket(&copy.name, &supervisor.bucket)?;
    let root = namespace_root(&copy.name, &class.unique_key);
    for ids in ids.chunks(BATCH) {
        copy.refresh(class).await?;
        let looked = ids.iter().cloned().map(|id| {
            let (bucket, object) = (bucket.clone(), format!("{root}{id}"));
            async move {
                match has_facets(bucket.store(), &object).await {
                    Ok(false) => Ok(()),
                    Ok(true) => Err(Ended::failed(format!(
                        "object {id} has facets (ctx.facets), which can't be copied"
                    ))),
                    Err(error) => {
                        let logged = format!("object {id}: its log in the bucket can't be read");
                        let reason = format!("{logged}: {error:#}");
                        Err(Ended::told(logged, reason))
                    }
                }
            }
        });
        let looked = futures::stream::iter(looked).buffered(CONCURRENCY);
        copy.until(looked.try_collect::<()>()).await??;
    }
    Ok(())
}
