use super::*;

const SELF_PID: u32 = 42;
const SELF_START: u64 = 900;
const INIT_START: u64 = 100;
const DEVICE: u64 = 4;
const INODE: u64 = 123;
fn boot() -> ActorId {
    ActorId::new("original-kernel-boot").unwrap()
}
fn stat(pid: u32, start: u64) -> String {
    let tail = (3..=22)
        .map(|field| {
            if field == 22 {
                start.to_string()
            } else {
                field.to_string()
            }
        })
        .collect::<Vec<_>>()
        .join(" ");
    format!("{pid} (fixture with ) delimiters) {tail}")
}
fn original() -> Sample {
    snapshot(
        boot(),
        SELF_PID,
        &stat(SELF_PID, SELF_START),
        &stat(1, INIT_START),
        [Namespace {
            device: DEVICE,
            inode: INODE,
        }; 2],
    )
    .unwrap()
}
#[test]
fn exact_repeated_view_retains_all_original_domain_facts() {
    let expected = ObservationDomain {
        boot: boot(),
        pid_namespace_device: DEVICE,
        pid_namespace_inode: INODE,
        init_start: Counter::new(INIT_START),
    };
    assert_eq!(
        consistent(Some(original()), Some(original()), Some(boot())),
        Observation::Known(expected)
    );
}
#[test]
fn missing_or_changed_view_is_unknown_without_an_absence_claim() {
    for missing in [0, 1, 2] {
        let first = (missing != 0).then(original);
        let second = (missing != 1).then(original);
        let final_boot = (missing != 2).then(boot);
        assert_eq!(consistent(first, second, final_boot), Observation::Unknown);
    }
    for changed in [
        "boot",
        "device",
        "namespace",
        "init-start",
        "self-pid",
        "self-start",
    ] {
        let mut second = original();
        match changed {
            "boot" => second.domain.boot = ActorId::new("replacement-boot").unwrap(),
            "device" => second.domain.pid_namespace_device += 1,
            "namespace" => second.domain.pid_namespace_inode += 1,
            "init-start" => second.domain.init_start = Counter::new(INIT_START + 1),
            "self-pid" => second.self_pid += 1,
            _ => second.self_start = Counter::new(SELF_START + 1),
        }
        assert_eq!(
            consistent(Some(original()), Some(second), Some(boot())),
            Observation::Unknown,
            "{changed}"
        );
    }
    assert_eq!(
        consistent(
            Some(original()),
            Some(original()),
            Some(ActorId::new("later-boot").unwrap())
        ),
        Observation::Unknown
    );
}
#[test]
fn mismounted_pid_views_and_malformed_stat_facts_are_unknown() {
    let namespace = Namespace {
        device: DEVICE,
        inode: INODE,
    };
    for namespaces in [
        [
            namespace,
            Namespace {
                device: DEVICE + 1,
                ..namespace
            },
        ],
        [
            namespace,
            Namespace {
                inode: INODE + 1,
                ..namespace
            },
        ],
        [Namespace {
            inode: 0,
            ..namespace
        }; 2],
    ] {
        assert!(
            snapshot(
                boot(),
                SELF_PID,
                &stat(SELF_PID, SELF_START),
                &stat(1, INIT_START),
                namespaces
            )
            .is_none()
        );
    }
    for (self_stat, init_stat) in [
        (stat(SELF_PID + 1, SELF_START), stat(1, INIT_START)),
        (stat(SELF_PID, SELF_START), stat(2, INIT_START)),
        (stat(SELF_PID, 0), stat(1, INIT_START)),
        (stat(SELF_PID, SELF_START), stat(1, 0)),
        ("malformed".into(), stat(1, INIT_START)),
        (stat(SELF_PID, SELF_START), "1 (truncated) S 0".into()),
    ] {
        assert!(snapshot(boot(), SELF_PID, &self_stat, &init_stat, [namespace; 2]).is_none());
    }
    assert!(stat_start(&stat(0, SELF_START), 0).is_none());
}
#[test]
#[ignore = "requires an existing Linux fixture with /proc mounted for its current PID namespace"]
fn actual_linux_fixture_observation_matches_current_kernel_view() {
    let Observation::Known(domain) = observe() else {
        panic!("existing Linux fixture must expose its own consistent /proc view")
    };
    assert_eq!(domain.boot, super::super::boot_identity().unwrap());
    let self_namespace = std::fs::metadata(SELF_NAMESPACE).unwrap();
    let init_namespace = std::fs::metadata(INIT_NAMESPACE).unwrap();
    assert_eq!(
        (domain.pid_namespace_device, domain.pid_namespace_inode),
        (self_namespace.dev(), self_namespace.ino())
    );
    assert_eq!(
        (self_namespace.dev(), self_namespace.ino()),
        (init_namespace.dev(), init_namespace.ino())
    );
    assert_eq!(domain.init_start, super::super::identity(1).unwrap().start);
    assert_eq!(
        stat_start(
            &std::fs::read_to_string(SELF_STAT).unwrap(),
            std::process::id()
        ),
        Some(super::super::identity(std::process::id()).unwrap().start)
    );
    assert_eq!(observe(), Observation::Known(domain));
}

#[test]
fn unavailable_non_utf8_and_oversized_stat_reads_remain_unknown() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("stat");
    let path = path.to_str().unwrap();
    assert!(bounded_stat(path).is_none());
    std::fs::write(path, [0xff]).unwrap();
    assert!(bounded_stat(path).is_none());
    std::fs::write(path, vec![b'x'; MAX_STAT_BYTES as usize + 1]).unwrap();
    assert!(bounded_stat(path).is_none());
    let valid = stat(SELF_PID, SELF_START);
    std::fs::write(path, &valid).unwrap();
    assert_eq!(bounded_stat(path), Some(valid));
}
