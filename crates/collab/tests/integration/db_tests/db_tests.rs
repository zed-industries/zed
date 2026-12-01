use crate::test_both_dbs;

use collab::db::RoomId;
use collab::db::*;
use pretty_assertions::assert_eq;
use rpc::{ConnectionId, proto};
use std::sync::Arc;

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
