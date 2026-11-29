//! Current source-account composition and query-bound catalog pagination.
use super::*;
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use ironloom_models::factory::{SourcePage, SourcePageData, SourceQuery};
use sha2::{Digest, Sha256};

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct SourceCursor {
    binding: String,
    host: usize,
    after: Option<ActorId>,
}

impl FactoryBackend {
    /// Browses only explicitly configured source accounts under current human authority.
    /// An unfiltered query visits each selected host in stable order; continuation never
    /// changes the query, project, session or source-account revision silently.
    pub async fn source_search(
        &self,
        session: AuthenticatedSession,
        project: Option<ProjectId>,
        query: SourceQuery,
    ) -> Result<SourcePage, ServiceError> {
        self.source_search_with(
            session,
            project,
            query,
            &crate::source_downloads::OfficialSourceCatalogs,
        )
        .await
    }
    pub(crate) async fn source_search_with(
        &self,
        session: AuthenticatedSession,
        project: Option<ProjectId>,
        query: SourceQuery,
        catalogs: &dyn crate::source_downloads::SourceCatalogs,
    ) -> Result<SourcePage, ServiceError> {
        let selected = self
            .source_search_bindings(&session, project.as_ref(), &query)
            .await?;
        let binding = search_binding(&query, &selected)?;
        let mut cursor = search_cursor(query.after.as_ref(), &binding, selected.len())?;
        let mut models = Vec::new();
        let mut next = None;
        while let Some((host, original)) = selected.get(cursor.host) {
            let access = self.source_access(&session, project.as_ref(), host).await?;
            if &access.binding != original {
                return Err(ServiceError::Conflict);
            }
            let page = catalogs
                .catalog(access)
                .map_err(|_| ServiceError::Unavailable)?
                .search(
                    SourceQuery::new(ironloom_models::factory::SourceQueryData {
                        host: Some(host.clone()),
                        after: cursor.after.take(),
                        ..(*query).clone()
                    })
                    .map_err(ServiceError::Validation)?,
                )
                .await
                .map_err(|_| ServiceError::Unavailable)?;
            if page.models.iter().any(|model| &model.source.host != host) {
                return Err(ServiceError::Unavailable);
            }
            models = page.models.clone();
            match &page.next_after {
                Some(after) => cursor.after = Some(after.clone()),
                None => cursor.host += 1,
            }
            next = if cursor.host < selected.len() {
                Some(encode_search_cursor(&SourceCursor {
                    binding: binding.clone(),
                    host: cursor.host,
                    after: cursor.after.clone(),
                })?)
            } else {
                None
            };
            if !models.is_empty() || next.is_none() {
                break;
            }
            // Return an empty source page with its continuation rather than polling an
            // unbounded number of source pages inside one service request.
            if cursor.after.is_some() {
                break;
            }
        }
        if self
            .source_search_bindings(&session, project.as_ref(), &query)
            .await?
            != selected
        {
            return Err(ServiceError::Conflict);
        }
        SourcePage::new(SourcePageData {
            models,
            next_after: next,
        })
        .map_err(ServiceError::Validation)
    }

    async fn source_search_bindings(
        &self,
        session: &AuthenticatedSession,
        project: Option<&ProjectId>,
        query: &SourceQuery,
    ) -> Result<Vec<(ActorId, ActorId)>, ServiceError> {
        let configuration = self
            .configuration(session.clone(), project.cloned())
            .await?;
        let mut hosts = match &query.host {
            Some(host) => vec![host.clone()],
            None => configuration
                .source_accounts
                .iter()
                .map(|account| account.host.clone())
                .collect(),
        };
        hosts.sort();
        let mut selected = Vec::with_capacity(hosts.len());
        for host in hosts {
            let access = self.source_access(session, project, &host).await?;
            selected.push((host, access.binding));
        }
        Ok(selected)
    }
}

fn search_binding(
    query: &SourceQuery,
    selected: &[(ActorId, ActorId)],
) -> Result<String, ServiceError> {
    let bytes = serde_json::to_vec(&(
        &query.query,
        &query.publisher,
        &query.host,
        query.limit,
        selected,
    ))
    .map_err(|_| ServiceError::Unavailable)?;
    Ok(hex::encode(Sha256::digest(bytes)))
}
fn search_cursor(
    after: Option<&ActorId>,
    binding: &str,
    hosts: usize,
) -> Result<SourceCursor, ServiceError> {
    let Some(after) = after else {
        return Ok(SourceCursor {
            binding: binding.to_owned(),
            host: 0,
            after: None,
        });
    };
    if after.as_str().len() > MAX_CURSOR_LENGTH {
        return Err(ServiceError::Conflict);
    }
    let cursor: SourceCursor = URL_SAFE_NO_PAD
        .decode(after.as_str())
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .ok_or(ServiceError::Conflict)?;
    if cursor.binding != binding || cursor.host >= hosts {
        return Err(ServiceError::Conflict);
    }
    Ok(cursor)
}
fn encode_search_cursor(cursor: &SourceCursor) -> Result<ActorId, ServiceError> {
    let encoded =
        URL_SAFE_NO_PAD.encode(serde_json::to_vec(cursor).map_err(|_| ServiceError::Unavailable)?);
    if encoded.len() > MAX_CURSOR_LENGTH {
        return Err(ServiceError::Unavailable);
    }
    actor(&encoded)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn continuation_retains_exact_host_position_and_rejects_changed_accounts_or_query() {
        let query = SourceQuery::new(ironloom_models::factory::SourceQueryData {
            query: "weights".into(),
            publisher: None,
            host: None,
            after: None,
            limit: Counter::new(2),
        })
        .unwrap();
        let mut selected = vec![(
            actor("huggingface").unwrap(),
            actor("account-revision-1").unwrap(),
        )];
        let binding = search_binding(&query, &selected).unwrap();
        let token = encode_search_cursor(&SourceCursor {
            binding: binding.clone(),
            host: 0,
            after: Some(actor("hub-cursor").unwrap()),
        })
        .unwrap();
        assert_eq!(
            search_cursor(Some(&token), &binding, 1)
                .unwrap()
                .after
                .unwrap()
                .as_str(),
            "hub-cursor"
        );
        selected[0].1 = actor("account-revision-2").unwrap();
        assert!(
            search_cursor(Some(&token), &search_binding(&query, &selected).unwrap(), 1).is_err()
        );
        assert!(search_cursor(Some(&token), &binding, 0).is_err());
        assert!(search_cursor(Some(&actor("invalid-cursor").unwrap()), &binding, 1).is_err());
        let changed = SourceQuery::new(ironloom_models::factory::SourceQueryData {
            limit: Counter::new(1),
            ..(*query).clone()
        })
        .unwrap();
        assert_ne!(binding, search_binding(&changed, &selected).unwrap());
    }
}
