use super::*;
use waing_bots_host::schedules::{Rule, Schedule};

#[test]
fn reconnect_preserves_a_pause_even_when_the_configured_time_changes() {
    let (dir, host) = profile();
    let fake = Fake::start();
    drop(bridge(&host, telegram(&fake), vec![morning()], T0));
    let mut rule = Rule {
        id: "brief",
        schedule: Some("0 9 * * *"),
        zone: Some("Asia/Yangon"),
        grace: 60 * MINUTE,
        enabled: false,
    };
    host.save_rule(&rule, T0 + MINUTE).unwrap();
    drop(host);
    let mut agent = Counting::default();
    let mut schedule = morning();
    for (time, minute) in [("0 9 * * *", 2), ("10 9 * * *", 3)] {
        schedule.schedule = time.into();
        let host = open(dir.path()).unwrap();
        let mut bot = bridge(
            &host,
            telegram(&fake),
            vec![schedule.clone()],
            T0 + minute * MINUTE,
        );
        bot.recover().unwrap();
        assert_eq!(host.next_run("brief").unwrap(), None);
        assert!(
            bot.tick(&mut agent, T0 + minute * MINUTE)
                .unwrap()
                .is_empty()
        );
        if minute == 3 {
            assert!(bot.tick(&mut agent, T0 + 170 * MINUTE).unwrap().is_empty());
        }
        assert!(agent.asks.is_empty());
        assert!(fake.posted().is_empty());
    }
    let host = open(dir.path()).unwrap();
    rule.enabled = true;
    rule.schedule = Some(&schedule.schedule);
    host.save_rule(&rule, T0 + 171 * MINUTE).unwrap();
    let tomorrow = T0 + (24 * 60 + 160) * MINUTE;
    assert_eq!(host.next_run("brief").unwrap(), Some(tomorrow));
    let due = tomorrow
        + Schedule::parse(&schedule.schedule)
            .unwrap()
            .spread("brief", rule.zone, T0, tomorrow);
    let mut bot = bridge(&host, telegram(&fake), vec![schedule], T0 + 172 * MINUTE);
    assert!(bot.tick(&mut agent, due - 1).unwrap().is_empty());
    let runs = bot.tick(&mut agent, due).unwrap();
    assert_eq!(runs.len(), 1);
    assert_eq!(host.history(runs[0]).unwrap().1, tomorrow);
    assert!(bot.tick(&mut agent, due).unwrap().is_empty());
    assert_eq!(agent.asks, ["morning brief"]);
    assert_eq!(fake.posted().len(), 1);
}

#[test]
fn an_invalid_later_rule_leaves_the_original_due_time_and_no_partial_inserts() {
    let (_dir, host) = profile();
    let fake = Fake::start();
    drop(bridge(&host, telegram(&fake), vec![morning()], T0));
    let mut edit = morning();
    edit.schedule = "0 10 * * *".into();
    let new = Scheduled {
        id: "new".into(),
        ..morning()
    };
    let bad = Scheduled {
        id: "bad".into(),
        schedule: "nonsense".into(),
        ..morning()
    };
    let result = Bridge::new(
        host.clone(),
        telegram(&fake),
        binding(),
        vec![edit, new, bad],
        T0 + MINUTE,
    );
    assert_eq!(result.err().unwrap().code, "invalid_schedule");
    assert_eq!(host.next_run("brief").unwrap(), Some(T0 + 150 * MINUTE));
    assert_eq!(host.next_run("new").unwrap(), None);
}

#[test]
fn duplicate_ids_cannot_mix_one_rules_time_with_anothers_destination() {
    let (_dir, host) = profile();
    let fake = Fake::start();
    let other = Scheduled {
        thread: "other".into(),
        schedule: "0 10 * * *".into(),
        ..morning()
    };
    let result = Bridge::new(
        host.clone(),
        telegram(&fake),
        binding(),
        vec![morning(), other],
        T0,
    );
    assert_eq!(result.err().unwrap().code, "invalid_rule");
    assert_eq!(host.next_run("brief").unwrap(), None);
}
