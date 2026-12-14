use crate::test_both_dbs;

use collab::db::RoomId;
use collab::db::*;
use futures::FutureExt;
use pretty_assertions::assert_eq;
use rpc::{ConnectionId, proto};
use std::sync::Arc;
use std::time::Duration;

test_both_dbs!(
    test_add_contacts,
    test_add_contacts_postgres,
    test_add_contacts_sqlite
);

async fn test_add_contacts(db: &Arc<Database>) {
    let mut user_ids = Vec::new();
    for _ in 0..3 {
        user_ids.push(db.create_user(false).await.unwrap().user_id);
    }

    let user_1 = user_ids[0];
    let user_2 = user_ids[1];
    let user_3 = user_ids[2];

    // User starts with no contacts
    assert_eq!(db.get_contacts(user_1).await.unwrap(), &[]);

    // User requests a contact. Both users see the pending request.
    db.send_contact_request(user_1, user_2).await.unwrap();
    assert!(!db.has_contact(user_1, user_2).await.unwrap());
    assert!(!db.has_contact(user_2, user_1).await.unwrap());
    assert_eq!(
        db.get_contacts(user_1).await.unwrap(),
        &[Contact::Outgoing { user_id: user_2 }],
    );
    assert_eq!(
        db.get_contacts(user_2).await.unwrap(),
        &[Contact::Incoming { user_id: user_1 }]
    );

    // User 2 dismisses the contact request notification without accepting or rejecting.
    // We shouldn't notify them again.
    db.dismiss_contact_notification(user_1, user_2)
        .await
        .unwrap_err();
    db.dismiss_contact_notification(user_2, user_1)
        .await
        .unwrap();
    assert_eq!(
        db.get_contacts(user_2).await.unwrap(),
        &[Contact::Incoming { user_id: user_1 }]
    );

    // User can't accept their own contact request
    db.respond_to_contact_request(user_1, user_2, true)
        .await
        .unwrap_err();

    // User accepts a contact request. Both users see the contact.
    db.respond_to_contact_request(user_2, user_1, true)
        .await
        .unwrap();
    assert_eq!(
        db.get_contacts(user_1).await.unwrap(),
        &[Contact::Accepted {
            user_id: user_2,
            busy: false,
        }],
    );
    assert!(db.has_contact(user_1, user_2).await.unwrap());
    assert!(db.has_contact(user_2, user_1).await.unwrap());
    assert_eq!(
        db.get_contacts(user_2).await.unwrap(),
        &[Contact::Accepted {
            user_id: user_1,
            busy: false,
        }]
    );

    // Users cannot re-request existing contacts.
    db.send_contact_request(user_1, user_2).await.unwrap_err();
    db.send_contact_request(user_2, user_1).await.unwrap_err();

    // Users can't dismiss notifications of them accepting other users' requests.
    db.dismiss_contact_notification(user_2, user_1)
        .await
        .unwrap_err();
    assert_eq!(
        db.get_contacts(user_1).await.unwrap(),
        &[Contact::Accepted {
            user_id: user_2,
            busy: false,
        }]
    );

    // Users can dismiss notifications of other users accepting their requests.
    db.dismiss_contact_notification(user_1, user_2)
        .await
        .unwrap();
    assert_eq!(
        db.get_contacts(user_1).await.unwrap(),
        &[Contact::Accepted {
            user_id: user_2,
            busy: false,
        }]
    );

    // Users send each other concurrent contact requests and
    // see that they are immediately accepted.
    db.send_contact_request(user_1, user_3).await.unwrap();
    db.send_contact_request(user_3, user_1).await.unwrap();
    assert_eq!(
        db.get_contacts(user_1).await.unwrap(),
        &[
            Contact::Accepted {
                user_id: user_2,
                busy: false,
            },
            Contact::Accepted {
                user_id: user_3,
                busy: false,
            }
        ]
    );
    assert_eq!(
        db.get_contacts(user_3).await.unwrap(),
        &[Contact::Accepted {
            user_id: user_1,
            busy: false,
        }],
    );

    // User declines a contact request. Both users see that it is gone.
    db.send_contact_request(user_2, user_3).await.unwrap();
    db.respond_to_contact_request(user_3, user_2, false)
        .await
        .unwrap();
    assert!(!db.has_contact(user_2, user_3).await.unwrap());
    assert!(!db.has_contact(user_3, user_2).await.unwrap());
    assert_eq!(
        db.get_contacts(user_2).await.unwrap(),
        &[Contact::Accepted {
            user_id: user_1,
            busy: false,
        }]
    );
    assert_eq!(
        db.get_contacts(user_3).await.unwrap(),
        &[Contact::Accepted {
            user_id: user_1,
            busy: false,
        }],
    );
}

test_both_dbs!(
    test_project_count,
    test_project_count_postgres,
    test_project_count_sqlite
);

async fn test_project_count(db: &Arc<Database>) {
    let owner_id = db.create_server("test").await.unwrap().0 as u32;

    let user1 = db.create_user(true).await.unwrap();
    let user2 = db.create_user(false).await.unwrap();

    let room_id = RoomId::from_proto(
        db.create_room(user1.user_id, ConnectionId { owner_id, id: 0 }, "")
            .await
            .unwrap()
            .id,
    );
    db.call(
        room_id,
        user1.user_id,
        ConnectionId { owner_id, id: 0 },
        user2.user_id,
        None,
    )
    .await
    .unwrap();
    db.join_room(room_id, user2.user_id, ConnectionId { owner_id, id: 1 })
        .await
        .unwrap();
    assert_eq!(db.project_count_excluding_admins().await.unwrap(), 0);

    db.share_project(
        room_id,
        ConnectionId { owner_id, id: 1 },
        &[],
        false,
        false,
        &[],
    )
    .await
    .unwrap();
    assert_eq!(db.project_count_excluding_admins().await.unwrap(), 1);

    db.share_project(
        room_id,
        ConnectionId { owner_id, id: 1 },
        &[],
        false,
        false,
        &[],
    )
    .await
    .unwrap();
    assert_eq!(db.project_count_excluding_admins().await.unwrap(), 2);

    // Projects shared by admins aren't counted.
    db.share_project(
        room_id,
        ConnectionId { owner_id, id: 0 },
        &[],
        false,
        false,
        &[],
    )
    .await
    .unwrap();
    assert_eq!(db.project_count_excluding_admins().await.unwrap(), 2);

    db.leave_room(ConnectionId { owner_id, id: 1 })
        .await
        .unwrap();
    assert_eq!(db.project_count_excluding_admins().await.unwrap(), 0);
}

test_both_dbs!(
    test_language_server_updates_from_non_hosts_are_rejected,
    test_language_server_updates_from_non_hosts_are_rejected_postgres,
    test_language_server_updates_from_non_hosts_are_rejected_sqlite
);

async fn test_language_server_updates_from_non_hosts_are_rejected(db: &Arc<Database>) {
    use proto::update_language_server::Variant;

    let host_user = super::new_test_user(db).await;
    let guest_user = super::new_test_user(db).await;
    let host = ConnectionId {
        owner_id: db.create_server("test").await.expect("create server").0 as u32,
        id: 1,
    };
    let guest = ConnectionId { id: 2, ..host };
    let same_id_on_another_server = ConnectionId {
        owner_id: db
            .create_server("test")
            .await
            .expect("create second server")
            .0 as u32,
        ..host
    };
    let channel = db
        .create_root_channel("test", host_user)
        .await
        .expect("create channel");
    db.set_channel_visibility(channel, ChannelVisibility::Public, host_user)
        .await
        .expect("make channel public");
    let (room, _, _) = db
        .join_channel(channel, host_user, host)
        .await
        .expect("host joins channel");
    let room_id = RoomId::from_proto(room.room.id);
    let (project_id, _) = db
        .share_project(room_id, host, &[], false, false, &[])
        .await
        .expect("share project")
        .into_inner();
    let (_, _, role) = db
        .join_channel(channel, guest_user, guest)
        .await
        .expect("guest joins channel");
    assert_eq!(role, ChannelRole::Guest);
    db.join_project(project_id, guest, guest_user, None, None)
        .await
        .expect("guest joins project");

    let language_server_id = 1;
    let update = |variant| proto::UpdateLanguageServer {
        project_id: project_id.to_proto(),
        language_server_id,
        variant: Some(variant),
        ..Default::default()
    };
    let metadata = |capabilities: &str| {
        Variant::MetadataUpdated(proto::ServerMetadataUpdated {
            capabilities: Some(capabilities.to_owned()),
            ..Default::default()
        })
    };
    db.start_language_server(
        &proto::StartLanguageServer {
            project_id: project_id.to_proto(),
            server: Some(proto::LanguageServer {
                id: language_server_id,
                name: "test".into(),
                ..Default::default()
            }),
            capabilities: "{}".into(),
        },
        host,
    )
    .await
    .expect("start language server");

    let host_capabilities = r#"{"hoverProvider":true}"#;
    let recipients = db
        .update_language_server(&update(metadata(host_capabilities)), host)
        .await
        .expect("host updates capabilities")
        .into_inner();
    assert_eq!(recipients, [guest]);

    let metadata_update = update(metadata("{}"));
    let removal = update(Variant::Removed(proto::ServerRemoved {}));
    for connection in [guest, same_id_on_another_server] {
        for update in [&metadata_update, &removal] {
            assert!(db.update_language_server(update, connection).await.is_err());
        }
    }
    db.set_room_participant_role(host_user, room_id, guest_user, ChannelRole::Member)
        .await
        .expect("promote guest to member");
    assert!(
        db.update_language_server(&metadata_update, guest)
            .await
            .is_err()
    );

    db.leave_project(project_id, guest)
        .await
        .expect("guest leaves project");
    let (project, _) = db
        .join_project(project_id, guest, guest_user, None, None)
        .await
        .expect("guest rejoins project")
        .into_inner();
    assert_eq!(
        project
            .language_servers
            .first()
            .map(|server| server.capabilities.as_str()),
        Some(host_capabilities)
    );
}

test_both_dbs!(
    test_language_server_update_does_not_deadlock_with_leave_room,
    test_language_server_update_does_not_deadlock_with_leave_room_postgres,
    test_language_server_update_does_not_deadlock_with_leave_room_sqlite
);

async fn test_language_server_update_does_not_deadlock_with_leave_room(db: &Arc<Database>) {
    let host_user = super::new_test_user(db).await;
    let guest_user = super::new_test_user(db).await;
    let host = ConnectionId {
        owner_id: db.create_server("test").await.expect("create server").0 as u32,
        id: 1,
    };
    let guest = ConnectionId { id: 2, ..host };
    let host_second_connection = ConnectionId { id: 3, ..host };

    let channel = db
        .create_root_channel("test", host_user)
        .await
        .expect("create channel");
    db.set_channel_visibility(channel, ChannelVisibility::Public, host_user)
        .await
        .expect("make channel public");
    let (room, _, _) = db
        .join_channel(channel, host_user, host)
        .await
        .expect("host joins channel");
    let room_id = RoomId::from_proto(room.room.id);
    let (project_id, _) = db
        .share_project(room_id, host, &[], false, false, &[])
        .await
        .expect("share project")
        .into_inner();
    db.join_channel(channel, guest_user, guest)
        .await
        .expect("guest joins channel");
    db.join_project(project_id, guest, guest_user, None, None)
        .await
        .expect("guest joins project");

    let language_server_id = 1;
    db.start_language_server(
        &proto::StartLanguageServer {
            project_id: project_id.to_proto(),
            server: Some(proto::LanguageServer {
                id: language_server_id,
                name: String::from("test"),
                ..proto::LanguageServer::default()
            }),
            capabilities: String::from("{}"),
        },
        host,
    )
    .await
    .expect("start language server");

    let stale_connection = db
        .stale_room_connection(host_user)
        .await
        .expect("check stale room connection");
    assert_eq!(stale_connection, Some(host));

    let (host_check_passed_sender, host_check_passed_receiver) =
        tokio::sync::oneshot::channel::<()>();
    let (proceed_to_update_sender, proceed_to_update_receiver) =
        tokio::sync::oneshot::channel::<()>();
    let (leave_waiting_for_lock_sender, leave_waiting_for_lock_receiver) =
        tokio::sync::oneshot::channel::<()>();

    let host_check_passed_sender =
        Arc::new(parking_lot::Mutex::new(Some(host_check_passed_sender)));
    let proceed_to_update_receiver =
        Arc::new(parking_lot::Mutex::new(Some(proceed_to_update_receiver)));
    let leave_waiting_for_lock_sender =
        Arc::new(parking_lot::Mutex::new(Some(leave_waiting_for_lock_sender)));

    let test_options = db.test_options.as_ref().expect("test options");
    *test_options
        .before_language_server_capabilities_update
        .lock() = Some(Arc::new(move || {
        let passed = host_check_passed_sender.lock().take();
        let proceed = proceed_to_update_receiver.lock().take();
        async move {
            if let Some(passed) = passed {
                passed.send(()).ok();
            }
            if let Some(proceed) = proceed {
                proceed.await.ok();
            }
        }
        .boxed()
    }));
    *test_options.before_optional_room_lock.lock() = Some(Arc::new(move || {
        let waiting = leave_waiting_for_lock_sender.lock().take();
        async move {
            if let Some(waiting) = waiting {
                waiting.send(()).ok();
            }
        }
        .boxed()
    }));

    let update = proto::UpdateLanguageServer {
        project_id: project_id.to_proto(),
        language_server_id,
        variant: Some(proto::update_language_server::Variant::MetadataUpdated(
            proto::ServerMetadataUpdated {
                capabilities: Some(String::from(r#"{"hoverProvider":true}"#)),
                ..proto::ServerMetadataUpdated::default()
            },
        )),
        ..proto::UpdateLanguageServer::default()
    };

    let (update_result, leave_result) = test_options.runtime.block_on(async {
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                let update_db = db.clone();
                let mut update_task = tokio::task::spawn_local(async move {
                    update_db
                        .update_language_server(&update, host)
                        .await
                        .map(|guard| guard.into_inner())
                });

                let early_update_result = tokio::time::timeout(Duration::from_secs(2), async {
                    tokio::select! {
                        result = host_check_passed_receiver => {
                            result.expect("host check should complete");
                            None
                        }
                        result = &mut update_task => Some(result),
                    }
                })
                .await
                .expect("update_language_server timed out before reaching hook");

                if let Some(result) = early_update_result {
                    panic!(
                        "update_language_server finished before reaching hook: {:?}",
                        result.expect("update task panicked")
                    );
                }

                let leave_db = db.clone();
                let mut leave_task = tokio::task::spawn_local(async move {
                    leave_db
                        .leave_room(host)
                        .await
                        .map(|guard| guard.map(|left_room| left_room.into_inner()))
                });

                let leave_lock_wait = tokio::time::timeout(Duration::from_secs(2), async {
                    tokio::select! {
                        _ = leave_waiting_for_lock_receiver => None,
                        result = &mut leave_task => Some(result),
                    }
                })
                .await;

                if leave_lock_wait.is_ok() {
                    tokio::task::yield_now().await;
                }

                proceed_to_update_sender.send(()).ok();

                let update_result = tokio::time::timeout(Duration::from_secs(2), update_task)
                    .await
                    .expect("update_language_server timed out (possible deadlock)")
                    .expect("update task panicked");
                let early_leave_result =
                    leave_lock_wait.expect("leave_room blocked before reaching room lock");
                let leave_result = match early_leave_result {
                    Some(result) => result.expect("leave task panicked"),
                    None => tokio::time::timeout(Duration::from_secs(2), leave_task)
                        .await
                        .expect("leave_room timed out (possible deadlock)")
                        .expect("leave task panicked"),
                };
                (update_result, leave_result)
            })
            .await
    });

    *test_options
        .before_language_server_capabilities_update
        .lock() = None;
    *test_options.before_optional_room_lock.lock() = None;

    assert_eq!(update_result.expect("host update should succeed"), [guest]);
    let left_room = leave_result
        .expect("leave_room should succeed")
        .expect("host should leave room");
    assert!(!left_room.deleted);
    let left_project = left_room
        .left_projects
        .get(&project_id)
        .expect("shared project should be unshared");
    assert!(left_project.should_unshare);
    assert_eq!(left_project.connection_ids, [guest]);

    assert!(db.get_project(project_id).await.is_err());
    db.join_channel(channel, host_user, host_second_connection)
        .await
        .expect("second connection joins channel");
}

test_both_dbs!(
    test_rejected_decline_call_does_not_retain_room_locks,
    test_rejected_decline_call_does_not_retain_room_locks_postgres,
    test_rejected_decline_call_does_not_retain_room_locks_sqlite
);

async fn test_rejected_decline_call_does_not_retain_room_locks(db: &Arc<Database>) {
    let user_id = super::new_test_user(db).await;

    assert_eq!(db.room_lock_count(), 0);
    for room_id in 1..=16 {
        assert!(
            db.decline_call(Some(RoomId(room_id)), user_id)
                .await
                .is_err()
        );
    }
    assert_eq!(db.room_lock_count(), 0);
}

test_both_dbs!(
    test_project_access_ignores_same_connection_id_on_another_server,
    test_project_access_ignores_same_connection_id_on_another_server_postgres,
    test_project_access_ignores_same_connection_id_on_another_server_sqlite
);

async fn test_project_access_ignores_same_connection_id_on_another_server(db: &Arc<Database>) {
    let host_user = super::new_test_user(db).await;
    let guest_user = super::new_test_user(db).await;
    let outsider_user = super::new_test_user(db).await;
    let host = ConnectionId {
        owner_id: db.create_server("test").await.expect("create server").0 as u32,
        id: 1,
    };
    let outsider = ConnectionId {
        owner_id: db
            .create_server("test")
            .await
            .expect("create second server")
            .0 as u32,
        ..host
    };
    let guest = ConnectionId { id: 2, ..outsider };

    let room_id = RoomId::from_proto(
        db.create_room(host_user, host, "")
            .await
            .expect("create room")
            .id,
    );
    db.call(room_id, host_user, host, guest_user, None)
        .await
        .expect("call guest");
    db.join_room(room_id, guest_user, guest)
        .await
        .expect("guest joins room");
    let (project_id, _) = db
        .share_project(room_id, host, &[], false, false, &[])
        .await
        .expect("share project")
        .into_inner();

    assert!(
        db.join_project(project_id, outsider, outsider_user, None, None)
            .await
            .is_err()
    );
    assert!(
        db.host_for_mutating_project_request(project_id, outsider)
            .await
            .is_err()
    );
    assert_eq!(
        db.host_for_mutating_project_request(project_id, guest)
            .await
            .expect("guest edits project"),
        host
    );
}

test_both_dbs!(
    test_connection_cleanup_ignores_same_connection_id_on_another_server,
    test_connection_cleanup_ignores_same_connection_id_on_another_server_postgres,
    test_connection_cleanup_ignores_same_connection_id_on_another_server_sqlite
);

async fn test_connection_cleanup_ignores_same_connection_id_on_another_server(db: &Arc<Database>) {
    let leaving_user = super::new_test_user(db).await;
    let staying_user = super::new_test_user(db).await;
    let leaving = ConnectionId {
        owner_id: db.create_server("test").await.expect("create server").0 as u32,
        id: 1,
    };
    let staying = ConnectionId {
        owner_id: db
            .create_server("test")
            .await
            .expect("create second server")
            .0 as u32,
        ..leaving
    };

    let leaving_channel = db
        .create_root_channel("leaving", leaving_user)
        .await
        .expect("create leaving channel");
    let staying_channel = db
        .create_root_channel("staying", staying_user)
        .await
        .expect("create staying channel");
    db.join_channel_buffer(leaving_channel, leaving_user, leaving)
        .await
        .expect("join leaving channel buffer");
    db.join_channel_buffer(staying_channel, staying_user, staying)
        .await
        .expect("join staying channel buffer");
    let left_channel_buffers = db
        .leave_channel_buffers(leaving)
        .await
        .expect("leave channel buffers");
    assert_eq!(
        left_channel_buffers
            .iter()
            .map(|left_channel_buffer| left_channel_buffer.channel_id)
            .collect::<Vec<_>>(),
        [leaving_channel]
    );

    let leader_user = super::new_test_user(db).await;
    let leader = ConnectionId { id: 2, ..leaving };
    let room_id = RoomId::from_proto(
        db.create_room(leader_user, leader, "")
            .await
            .expect("create room")
            .id,
    );
    for (user, connection) in [(leaving_user, leaving), (staying_user, staying)] {
        db.call(room_id, leader_user, leader, user, None)
            .await
            .expect("call participant");
        db.join_room(room_id, user, connection)
            .await
            .expect("participant joins room");
    }
    let (project_id, _) = db
        .share_project(room_id, leader, &[], false, false, &[])
        .await
        .expect("share project")
        .into_inner();
    for follower in [leaving, staying] {
        db.follow(room_id, project_id, leader, follower)
            .await
            .expect("follow leader");
    }
    let left_room = db
        .leave_room(leaving)
        .await
        .expect("leave room")
        .expect("left room")
        .into_inner();
    assert_eq!(
        left_room.room.followers,
        [proto::Follower {
            leader_id: Some(proto::PeerId::from(leader)),
            follower_id: Some(proto::PeerId::from(staying)),
            project_id: project_id.to_proto(),
        }]
    );
}
