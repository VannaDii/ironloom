use super::*;

#[tokio::test]
#[ignore = "requires fresh IRONLOOM_CREDENTIALS_TEST_DATABASE_URL and stock IRONLOOM_TEST_OPENFGA_URL"]
async fn direct_fga_revoke_survives_rotation_other_shares_and_applied_receipt_replay() {
    let store = Store::connect(&std::env::var("IRONLOOM_CREDENTIALS_TEST_DATABASE_URL").unwrap())
        .await
        .unwrap();
    let installation = ActorId::new(format!("credential-deltas-{}", uuid::Uuid::new_v4())).unwrap();
    store
        .initialize(&installation, b"fixture-token")
        .await
        .unwrap();
    let authority = Arc::new(
        LiveAuthority::open(
            store.clone(),
            OpenFga::new(std::env::var("IRONLOOM_TEST_OPENFGA_URL").unwrap(), None).unwrap(),
        )
        .await
        .unwrap(),
    );
    let auth = Arc::new(
        AuthenticationBackend::new(
            store.clone(),
            authority.clone(),
            SecretCipher::new(&[9; 32]),
            BTreeMap::new(),
        )
        .await
        .unwrap(),
    );
    let owner = auth
        .register(
            serde_json::from_value(
                json!({"username":"delta-owner","password":"fixture-password-only"}),
            )
            .unwrap(),
            None,
            Some("fixture-token"),
        )
        .await
        .unwrap();
    auth.bootstrap(
        owner.session.clone(),
        serde_json::from_value(json!({"token":"fixture-token"})).unwrap(),
    )
    .await
    .unwrap();
    let bob = auth
        .register(
            serde_json::from_value(
                json!({"username":"delta-bob","password":"fixture-password-only"}),
            )
            .unwrap(),
            Some(owner.session.clone()),
            None,
        )
        .await
        .unwrap();
    let charlie = auth
        .register(
            serde_json::from_value(
                json!({"username":"delta-charlie","password":"fixture-password-only"}),
            )
            .unwrap(),
            Some(owner.session.clone()),
            None,
        )
        .await
        .unwrap();
    let backend = FactoryBackend::new(
        store.clone(),
        auth.clone(),
        authority.clone(),
        BackendInfrastructure {
            node_id: NodeId::new("delta-node").unwrap(),
            providers: BTreeSet::new(),
            engines: vec![],
            devices: vec![],
            sandbox_available: false,
            projects_root: "/fixture/projects".into(),
        },
    )
    .await
    .unwrap();
    let created = backend
        .credential(
            owner.session.clone(),
            request(
                "create-delta",
                None,
                0,
                "create",
                json!({"label":"original","secret":{"type":"token","value":"fixture-original"}}),
            ),
        )
        .await
        .unwrap()
        .unwrap();
    let credential = &created.credential_id;
    let grant = request(
        "grant-bob",
        Some(credential),
        1,
        "share",
        json!({"grantee":bob.session.operator_id,"permissions":["view","use_credential"]}),
    );
    backend
        .credential(owner.session.clone(), grant.clone())
        .await
        .unwrap();
    let bob_user = Relationship::new(
        format!("operator:{}", bob.session.operator_id.as_str()),
        "user",
        format!("credential:{}", credential.as_str()),
    )
    .unwrap();
    // LiveAuthority::write calls the stock FGA API directly; no metadata share command is involved.
    authority
        .write(vec![], vec![bob_user.clone()])
        .await
        .unwrap();
    let permission = || {
        AuthorityCheck::new(ironloom_policy::factory::AuthorityCheckData {
            operator_id: bob.session.operator_id.clone(),
            worker_id: None,
            assignment_id: None,
            resource: ironloom_policy::factory::Resource::new(
                ironloom_policy::factory::ResourceData {
                    kind: ironloom_policy::factory::ResourceKind::Credential,
                    id: ActorId::new(credential.as_str()).unwrap(),
                    project_id: None,
                },
            )
            .unwrap(),
            permission: ironloom_policy::factory::Permission::UseCredential,
            authorization_model: ironloom_runtime::authentication::model_revision(),
        })
        .unwrap()
    };
    assert_eq!(
        authority.check(permission()).await,
        AuthorizationOutcome::Denied
    );
    backend
        .credential(
            owner.session.clone(),
            request(
                "rotate",
                Some(credential),
                2,
                "replace",
                json!({"label":"rotated","secret":{"type":"token","value":"fixture-rotated"}}),
            ),
        )
        .await
        .unwrap();
    assert_eq!(
        authority.check(permission()).await,
        AuthorizationOutcome::Denied,
        "metadata/secret rotation must not replay historical shares"
    );
    let charlie_grant = request(
        "grant-charlie",
        Some(credential),
        3,
        "share",
        json!({"grantee":charlie.session.operator_id,"permissions":["share"]}),
    );
    backend
        .credential(owner.session.clone(), charlie_grant)
        .await
        .unwrap();
    backend
        .credential(
            charlie.session.clone(),
            request(
                "charlie-shares",
                Some(credential),
                4,
                "share",
                json!({"grantee":owner.session.operator_id,"permissions":["view"]}),
            ),
        )
        .await
        .unwrap_err();
    // A different authorized user's share of a different tuple must not restore Bob's use.
    backend
        .credential(
            charlie.session.clone(),
            request(
                "charlie-view-bob",
                Some(credential),
                4,
                "share",
                json!({"grantee":bob.session.operator_id,"permissions":["view"]}),
            ),
        )
        .await
        .unwrap();
    assert_eq!(
        authority.check(permission()).await,
        AuthorizationOutcome::Denied,
        "an unrelated exact share cannot restore use"
    );
    backend
        .credential(owner.session.clone(), grant)
        .await
        .unwrap();
    assert_eq!(
        authority.check(permission()).await,
        AuthorizationOutcome::Denied,
        "proven-applied command replay cannot regrant"
    );
    backend
        .credential(
            owner.session.clone(),
            request(
                "explicit-regrant",
                Some(credential),
                5,
                "share",
                json!({"grantee":bob.session.operator_id,"permissions":["use_credential"]}),
            ),
        )
        .await
        .unwrap();
    assert_eq!(
        authority.check(permission()).await,
        AuthorizationOutcome::Allowed
    );
    backend.credential(owner.session.clone(),request("explicit-revoke",Some(credential),6,"share",json!({"grantee":bob.session.operator_id,"permissions":["use_credential"],"revoke":true}))).await.unwrap();
    assert_eq!(
        authority.check(permission()).await,
        AuthorizationOutcome::Denied
    );
    // A single owning connection must commit admission and its later exact receipt without
    // needing a second pool slot. Concurrent receipt replays must also make progress.
    let options: sqlx::postgres::PgConnectOptions =
        std::env::var("IRONLOOM_CREDENTIALS_TEST_DATABASE_URL")
            .unwrap()
            .parse()
            .unwrap();
    let limited = Store::from_pool(
        sqlx::postgres::PgPoolOptions::new()
            .max_connections(1)
            .acquire_timeout(std::time::Duration::from_secs(2))
            .connect_with(options)
            .await
            .unwrap(),
    );
    let limited_backend = FactoryBackend::new(
        limited.clone(),
        auth.clone(),
        authority.clone(),
        BackendInfrastructure {
            node_id: NodeId::new("delta-node").unwrap(),
            providers: BTreeSet::new(),
            engines: vec![],
            devices: vec![],
            sandbox_available: false,
            projects_root: "/fixture/projects".into(),
        },
    )
    .await
    .unwrap();
    let prepared = request(
        "prepared-create",
        None,
        0,
        "create",
        json!({"label":"prepared","secret":{"type":"token","value":"fixture-prepared"}}),
    );
    let summary = tokio::time::timeout(
        std::time::Duration::from_secs(2),
        limited_backend.credential(owner.session.clone(), prepared.clone()),
    )
    .await
    .unwrap()
    .unwrap()
    .unwrap();
    assert_eq!(summary.revision.get(), 1);
    let (first, second) = tokio::join!(
        limited_backend.credential(owner.session.clone(), prepared.clone()),
        limited_backend.credential(owner.session.clone(), prepared)
    );
    assert_eq!(first.unwrap().unwrap().revision.get(), 1);
    assert_eq!(second.unwrap().unwrap().revision.get(), 1);
    assert_eq!(backend.recover_grants().await.unwrap(), 0);
    limited.close().await;
    // Actual stock FGA application followed by a lost result remains admitted/unknown. Neither
    // retry, maintenance, tuple equality nor a newer share may replay/clear the original effect.
    let lost = Arc::new(LostResult {
        inner: authority.clone(),
        lose: AtomicBool::new(false),
        calls: std::sync::atomic::AtomicUsize::new(0),
    });
    let uncertain_backend = FactoryBackend::new(
        store.clone(),
        auth.clone(),
        lost.clone(),
        BackendInfrastructure {
            node_id: NodeId::new("delta-node").unwrap(),
            providers: BTreeSet::new(),
            engines: vec![],
            devices: vec![],
            sandbox_available: false,
            projects_root: "/fixture/projects".into(),
        },
    )
    .await
    .unwrap();
    let uncertain = request(
        "lost-original",
        Some(credential),
        7,
        "share",
        json!({"grantee":bob.session.operator_id,"permissions":["use_credential"]}),
    );
    lost.lose.store(true, Ordering::SeqCst);
    assert!(matches!(
        uncertain_backend
            .credential(owner.session.clone(), uncertain.clone())
            .await,
        Err(ServiceError::Unavailable)
    ));
    assert_eq!(
        authority.check(permission()).await,
        AuthorizationOutcome::Allowed,
        "the original really applied before result loss"
    );
    authority.write(vec![], vec![bob_user]).await.unwrap();
    assert!(matches!(
        uncertain_backend
            .credential(owner.session.clone(), uncertain)
            .await,
        Err(ServiceError::Unavailable)
    ));
    assert!(matches!(
        uncertain_backend.recover_grants().await,
        Err(ServiceError::Unavailable)
    ));
    assert!(matches!(
        uncertain_backend
            .credential(
                owner.session.clone(),
                request(
                    "blocked-new-share",
                    Some(credential),
                    8,
                    "share",
                    json!({"grantee":bob.session.operator_id,"permissions":["use_credential"]})
                )
            )
            .await,
        Err(ServiceError::Conflict)
    ));
    uncertain_backend
        .credential(
            owner.session.clone(),
            request(
                "metadata-during-unknown",
                Some(credential),
                8,
                "replace",
                json!({"label":"metadata-only","secret":{"type":"token","value":"fixture-newer"}}),
            ),
        )
        .await
        .unwrap();
    assert!(
        matches!(
            uncertain_backend.recover_grants().await,
            Err(ServiceError::Unavailable)
        ),
        "unrelated metadata cannot clear uncertainty"
    );
    assert_eq!(
        lost.calls.load(Ordering::SeqCst),
        1,
        "unknown original must not be sent again"
    );
    assert_eq!(
        authority.check(permission()).await,
        AuthorizationOutcome::Denied
    );
    store.close().await;
}

struct LostResult {
    inner: Arc<LiveAuthority>,
    lose: AtomicBool,
    calls: std::sync::atomic::AtomicUsize,
}
impl Authority for LostResult {
    fn check(&self, request: AuthorityCheck) -> BoxFuture<'_, AuthorizationOutcome> {
        self.inner.check(request)
    }
    fn write(
        &self,
        writes: Vec<Relationship>,
        deletes: Vec<Relationship>,
    ) -> BoxFuture<'_, Result<(), AuthorizationError>> {
        Box::pin(async move {
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.inner.write(writes, deletes).await?;
            if self.lose.swap(false, Ordering::SeqCst) {
                return Err(AuthorizationError::Unavailable);
            }
            Ok(())
        })
    }
    fn bootstrap(&self, operator: OperatorId) -> BoxFuture<'_, Result<(), AuthorizationError>> {
        self.inner.bootstrap(operator)
    }
}
