/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */
//! `GKSession` and `GKPeerPickerController`.
//!
//! When network access is enabled (`--allow-network-access` / Android "Allow
//! game network access"), `GKSession` and `GKPeerPickerController` discover
//! compatible peers over LAN UDP broadcast and exchange reliable (TCP) and
//! unreliable (UDP) payloads using PomeHLE's local P2P transport. When network
//! access is disabled, no sockets are opened and `GKPeerPickerController`
//! cancels asynchronously.

use super::local_network::alias;
use super::rooms;
use crate::frameworks::foundation::{ns_array, ns_string, NSInteger, NSTimeInterval, NSUInteger};
use crate::lan;
use crate::libc::ifaddrs;
use crate::mem::{ConstVoidPtr, MutPtr, MutVoidPtr};
use crate::objc::{
    autorelease, id, msg, msg_class, nil, objc_classes, release, retain, ClassExports, HostObject,
    NSZonePtr,
};
use crate::options::Options;
use crate::transport::{Config, Delivery, Event, PlayerId, Role, Transport};
use crate::Environment;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, VecDeque};
use std::net::{Ipv4Addr, SocketAddrV4};
use std::time::Instant;

const GKSessionModeServer: NSInteger = 0;
const GKSessionModeClient: NSInteger = 1;
const GKSessionModePeer: NSInteger = 2;

#[allow(dead_code)]
const GKSendDataReliable: NSInteger = 0;
const GKSendDataUnreliable: NSInteger = 1;

#[allow(dead_code)]
const GKPeerStateAvailable: NSInteger = 0;
#[allow(dead_code)]
const GKPeerStateUnavailable: NSInteger = 1;
const GKPeerStateConnected: NSInteger = 2;
const GKPeerStateDisconnected: NSInteger = 3;
#[allow(dead_code)]
const GKPeerStateConnecting: NSInteger = 4;

const GKPeerPickerConnectionTypeNearby: NSUInteger = 1 << 1;

const GKS_MAGIC: &[u8; 4] = b"GKS1";
const GKS_KIND_HELLO: u8 = 1;
const GKS_KIND_DATA: u8 = 2;
const MAX_PENDING_RX: usize = 64;

#[derive(Default)]
pub(super) struct State {
    /// Weak references to live `GKSession*` objects with active LAN
    /// transport/discovery.
    active_sessions: Vec<id>,
    /// Weak references to live `GKPeerPickerController*` objects waiting for a
    /// peer.
    active_pickers: Vec<id>,
    pumping: bool,
}

struct PeerInfo {
    alias: String,
    display_name: String,
    state: NSInteger,
}

struct GKSessionHostObject {
    /// `NSString*`
    session_id: id,
    /// `NSString*`
    display_name: id,
    /// `NSString*` (local peer ID)
    peer_id: id,
    session_mode: NSInteger,
    /// Weak reference (`id<GKSessionDelegate>`)
    delegate: id,
    /// Weak reference to data receive handler
    data_handler: id,
    data_context: MutVoidPtr,
    available: bool,
    disconnect_timeout: NSTimeInterval,
    /// Local transport identity
    local_player: PlayerId,
    /// Active LAN room directory and P2P transport
    rooms: rooms::State,
    transport: Option<Transport>,
    /// Whether LAN networking has been started for this session
    started: bool,
    /// Connected / known peers keyed by transport PlayerId
    peers: BTreeMap<PlayerId, PeerInfo>,
    /// Packets received before `setDataReceiveHandler:withContext:` was called
    pending_rx: VecDeque<(PlayerId, Vec<u8>)>,
    /// Weak reference to a `GKPeerPickerController*` waiting on this session,
    /// if any
    owner_picker: id,
}
impl HostObject for GKSessionHostObject {}

struct GKPeerPickerControllerHostObject {
    /// Weak reference (`id<GKPeerPickerControllerDelegate>`)
    delegate: id,
    connection_types_mask: NSUInteger,
    visible: bool,
    /// Retained `GKSession*` while the picker is active
    session: id,
    deadline: Option<Instant>,
}
impl HostObject for GKPeerPickerControllerHostObject {}

fn compatibility_tag(env: &Environment, session_id_str: &str) -> [u8; 16] {
    let mut hasher = Sha256::new();
    hasher.update(b"PomeHLE-GKSession-v1\0");
    hasher.update(env.bundle.bundle_identifier().as_bytes());
    hasher.update(b"\0");
    hasher.update(session_id_str.as_bytes());
    let digest = hasher.finalize();
    let mut out = [0u8; 16];
    out.copy_from_slice(&digest[..16]);
    out
}

fn effective_session_options(env: &Environment, session_mode: NSInteger) -> Options {
    let mut opts = env.options.clone();
    if opts.gamekit_role.is_none() && opts.gamekit_discover.is_none() {
        match session_mode {
            GKSessionModeServer => {
                opts.gamekit_role = Some(Role::Host);
                opts.gamekit_auto = false;
                opts.gamekit_room.get_or_insert_with(|| "PomeHLE".into());
            }
            GKSessionModeClient => {
                opts.gamekit_discover = Some("auto".into());
                opts.gamekit_auto = false;
            }
            _ => {
                opts.gamekit_auto = true;
            }
        }
    }
    if opts.gamekit_broadcasts.is_empty() {
        let port = opts.gamekit_discovery_bind.port();
        let port = if port == 0 { lan::DEFAULT_PORT } else { port };
        let mut targets = vec![SocketAddrV4::new(Ipv4Addr::BROADCAST, port)];
        for iface in ifaddrs::real_ipv4_interfaces() {
            if iface.ip.is_loopback() {
                continue;
            }
            if let Some(bc) = iface.broadcast {
                let addr = SocketAddrV4::new(bc, port);
                if !targets.contains(&addr) && targets.len() < 16 {
                    targets.push(addr);
                }
            }
        }
        if opts.gamekit_bind.ip().is_loopback() {
            let lo = SocketAddrV4::new(Ipv4Addr::LOCALHOST, port);
            if !targets.contains(&lo) && targets.len() < 16 {
                targets.push(lo);
            }
        }
        opts.gamekit_broadcasts = targets;
    }
    opts
}

fn register_active_session(env: &mut Environment, session: id) {
    let list = &mut env.framework_state.game_kit.sessions.active_sessions;
    if !list.contains(&session) {
        list.push(session);
    }
}

fn unregister_active_session(env: &mut Environment, session: id) {
    env.framework_state
        .game_kit
        .sessions
        .active_sessions
        .retain(|&s| s != session);
}

fn register_active_picker(env: &mut Environment, picker: id) {
    let list = &mut env.framework_state.game_kit.sessions.active_pickers;
    if !list.contains(&picker) {
        list.push(picker);
    }
}

fn unregister_active_picker(env: &mut Environment, picker: id) {
    env.framework_state
        .game_kit
        .sessions
        .active_pickers
        .retain(|&p| p != picker);
}

fn start_session_networking(env: &mut Environment, session: id, max_players: usize) {
    if !env.options.network_access {
        return;
    }
    let (already_started, session_id_obj, session_mode, local_player) = {
        let host = env.objc.borrow::<GKSessionHostObject>(session);
        (
            host.started,
            host.session_id,
            host.session_mode,
            host.local_player,
        )
    };
    if already_started {
        return;
    }
    let session_id_str = if session_id_obj != nil {
        ns_string::to_rust_string(env, session_id_obj).into_owned()
    } else {
        String::new()
    };
    let compat = compatibility_tag(env, &session_id_str);
    let opts = effective_session_options(env, session_mode);
    let mut cfg = Config::new(local_player, opts.gamekit_bind, compat);
    cfg.unreliable = true;
    cfg.max_players = max_players.clamp(2, crate::transport::MAX_PLAYERS);

    let start_res = {
        let host = env.objc.borrow_mut::<GKSessionHostObject>(session);
        host.started = true;
        host.rooms.start(&opts, cfg)
    };
    match start_res {
        Ok(Some((cfg, role))) => match Transport::start(cfg, role) {
            Ok(transport) => {
                env.objc
                    .borrow_mut::<GKSessionHostObject>(session)
                    .transport = Some(transport);
                log!(
                    "[GKSession] started LAN transport for {:?} (sessionID={:?}, role={:?})",
                    session,
                    session_id_str,
                    role
                );
            }
            Err(e) => {
                log!("[GKSession] failed to start LAN transport: {e}");
                env.objc.borrow_mut::<GKSessionHostObject>(session).started = false;
                return;
            }
        },
        Ok(None) => {
            log!(
                "[GKSession] started LAN discovery for {:?} (sessionID={:?})",
                session,
                session_id_str
            );
        }
        Err(e) => {
            log!("[GKSession] failed to start LAN discovery: {e}");
            env.objc.borrow_mut::<GKSessionHostObject>(session).started = false;
            return;
        }
    }
    register_active_session(env, session);
}

fn stop_session_networking(env: &mut Environment, session: id, notify_disconnect: bool) {
    let (disconnected_aliases, delegate) = {
        let host = env.objc.borrow_mut::<GKSessionHostObject>(session);
        host.transport = None;
        host.rooms = rooms::State::default();
        host.started = false;
        host.pending_rx.clear();
        let mut aliases = Vec::new();
        for peer in host.peers.values_mut() {
            if peer.state == GKPeerStateConnected {
                peer.state = GKPeerStateDisconnected;
                aliases.push(peer.alias.clone());
            }
        }
        (aliases, host.delegate)
    };
    unregister_active_session(env, session);
    if notify_disconnect && delegate != nil && !disconnected_aliases.is_empty() {
        retain(env, session);
        retain(env, delegate);
        let sel = env
            .objc
            .register_host_selector("session:peer:didChangeState:".to_string(), &mut env.mem);
        let responds: bool = msg![env; delegate respondsToSelector:sel];
        if responds {
            for peer_alias in disconnected_aliases {
                let peer_str = ns_string::from_rust_string(env, peer_alias);
                () = msg![env; delegate session:session peer:peer_str didChangeState:GKPeerStateDisconnected];
                release(env, peer_str);
            }
        }
        release(env, delegate);
        release(env, session);
    }
}

fn send_hello(env: &mut Environment, session: id, peer: PlayerId) {
    let display_name_obj = env.objc.borrow::<GKSessionHostObject>(session).display_name;
    let display_name = if display_name_obj != nil {
        ns_string::to_rust_string(env, display_name_obj).into_owned()
    } else {
        "iPhone".to_string()
    };
    let mut frame = Vec::with_capacity(5 + display_name.len());
    frame.extend_from_slice(GKS_MAGIC);
    frame.push(GKS_KIND_HELLO);
    frame.extend_from_slice(display_name.as_bytes());
    if let Some(transport) = &env.objc.borrow::<GKSessionHostObject>(session).transport {
        let _ = transport.try_send(peer, frame, Delivery::ReliableOrdered);
    }
}

fn deliver_data_packet(env: &mut Environment, session: id, from: PlayerId, payload: Vec<u8>) {
    let (handler, context, peer_alias) = {
        let host = env.objc.borrow_mut::<GKSessionHostObject>(session);
        if host.data_handler == nil {
            if host.pending_rx.len() < MAX_PENDING_RX {
                host.pending_rx.push_back((from, payload));
            }
            return;
        }
        let peer_alias = host
            .peers
            .get(&from)
            .map(|p| p.alias.clone())
            .unwrap_or_else(|| alias(from));
        (host.data_handler, host.data_context, peer_alias)
    };
    retain(env, session);
    retain(env, handler);
    let sel = env.objc.register_host_selector(
        "receiveData:fromPeer:inSession:context:".to_string(),
        &mut env.mem,
    );
    let responds: bool = msg![env; handler respondsToSelector:sel];
    if responds {
        let data: id = if payload.is_empty() {
            msg_class![env; NSData new]
        } else {
            let ptr = env.mem.alloc(payload.len() as u32);
            env.mem
                .bytes_at_mut(ptr.cast(), payload.len() as u32)
                .copy_from_slice(&payload);
            let data: id = msg_class![env; NSData alloc];
            msg![env; data initWithBytesNoCopy:ptr length:(payload.len() as u32)]
        };
        let peer_str = ns_string::from_rust_string(env, peer_alias);
        () =
            msg![env; handler receiveData:data fromPeer:peer_str inSession:session context:context];
        release(env, peer_str);
        release(env, data);
    }
    release(env, handler);
    release(env, session);
}

fn flush_pending_rx(env: &mut Environment, session: id) {
    loop {
        let next = env
            .objc
            .borrow_mut::<GKSessionHostObject>(session)
            .pending_rx
            .pop_front();
        let Some((from, payload)) = next else {
            break;
        };
        if env.objc.borrow::<GKSessionHostObject>(session).data_handler == nil {
            env.objc
                .borrow_mut::<GKSessionHostObject>(session)
                .pending_rx
                .push_front((from, payload));
            break;
        }
        deliver_data_packet(env, session, from, payload);
    }
}

fn make_comm_error(env: &mut Environment, message: &str) -> id {
    let domain = ns_string::from_rust_string(env, "GKSessionErrorDomain".to_string());
    let desc_key = ns_string::from_rust_string(env, "NSLocalizedDescription".to_string());
    let desc_val = ns_string::from_rust_string(env, message.to_string());
    let user_info: id = msg_class![env; NSDictionary dictionaryWithObject:desc_val forKey:desc_key];
    let err: id = msg_class![env; NSError errorWithDomain:domain code:3i32 userInfo:user_info];
    release(env, domain);
    release(env, desc_key);
    release(env, desc_val);
    err
}

fn send_payload_to_peers(
    env: &mut Environment,
    session: id,
    targets: Vec<PlayerId>,
    data: id,
    mode: NSInteger,
    error: MutPtr<id>,
) -> bool {
    if !error.is_null() {
        env.mem.write(error, nil);
    }
    if targets.is_empty() {
        if !error.is_null() {
            let err = make_comm_error(env, "No connected peers");
            env.mem.write(error, err);
        }
        return false;
    }
    let delivery = if mode == GKSendDataUnreliable {
        Delivery::Unreliable
    } else {
        Delivery::ReliableOrdered
    };
    let bytes: Vec<u8> = if data == nil {
        Vec::new()
    } else {
        let len: NSUInteger = msg![env; data length];
        if len == 0 {
            Vec::new()
        } else {
            let ptr: ConstVoidPtr = msg![env; data bytes];
            env.mem.bytes_at(ptr.cast(), len).to_vec()
        }
    };
    let mut frame = Vec::with_capacity(5 + bytes.len());
    frame.extend_from_slice(GKS_MAGIC);
    frame.push(GKS_KIND_DATA);
    frame.extend_from_slice(&bytes);

    let mut all_ok = true;
    for peer in targets {
        let res = match &env.objc.borrow::<GKSessionHostObject>(session).transport {
            Some(transport) => transport.try_send(peer, frame.clone(), delivery),
            None => Err(crate::transport::SendError::Stopped),
        };
        if let Err(e) = res {
            log!("[GKSession] send failed to {}: {:?}", alias(peer), e);
            all_ok = false;
        }
    }
    if !all_ok && !error.is_null() {
        let err = make_comm_error(env, "Failed to send data to peer");
        env.mem.write(error, err);
    }
    all_ok
}

fn pump_session(env: &mut Environment, session: id) {
    // 1. Poll LAN room discovery (may start or switch Transport)
    let room_action = env
        .objc
        .borrow_mut::<GKSessionHostObject>(session)
        .rooms
        .poll();
    if let Some(res) = room_action {
        match res {
            Ok((cfg, role)) => match Transport::start(cfg, role) {
                Ok(transport) => {
                    env.objc
                        .borrow_mut::<GKSessionHostObject>(session)
                        .transport = Some(transport);
                    log!(
                        "[GKSession] switched LAN transport for {:?} (role={:?})",
                        session,
                        role
                    );
                }
                Err(e) => {
                    log!("[GKSession] failed to start discovered LAN transport: {e}");
                }
            },
            Err(e) => {
                log!("[GKSession] LAN room discovery error: {e}");
            }
        }
    }

    // 2. Drain Transport events (bounded per tick)
    for _ in 0..32 {
        let event = {
            let host = env.objc.borrow_mut::<GKSessionHostObject>(session);
            let Some(transport) = host.transport.as_mut() else {
                break;
            };
            transport.poll()
        };
        let Some(event) = event else {
            break;
        };

        let accepting = {
            let host = env.objc.borrow::<GKSessionHostObject>(session);
            host.available || host.owner_picker != nil
        };
        if let Err(e) = env
            .objc
            .borrow_mut::<GKSessionHostObject>(session)
            .rooms
            .observe(&event, accepting)
        {
            log!("[GKSession] rooms observe error: {e}");
        }

        match event {
            Event::PeerConnected(peer) => {
                let peer_alias = alias(peer);
                let (owner_picker, delegate) = {
                    let host = env.objc.borrow_mut::<GKSessionHostObject>(session);
                    host.peers.insert(
                        peer,
                        PeerInfo {
                            alias: peer_alias.clone(),
                            display_name: peer_alias.clone(),
                            state: GKPeerStateConnected,
                        },
                    );
                    let picker = host.owner_picker;
                    host.owner_picker = nil;
                    (picker, host.delegate)
                };
                send_hello(env, session, peer);

                if owner_picker != nil {
                    let picker_delegate = {
                        let ph = env
                            .objc
                            .borrow_mut::<GKPeerPickerControllerHostObject>(owner_picker);
                        ph.visible = false;
                        ph.deadline = None;
                        ph.delegate
                    };
                    unregister_active_picker(env, owner_picker);
                    if picker_delegate != nil {
                        retain(env, owner_picker);
                        retain(env, session);
                        retain(env, picker_delegate);
                        let sel = env.objc.register_host_selector(
                            "peerPickerController:didConnectPeer:toSession:".to_string(),
                            &mut env.mem,
                        );
                        let responds: bool = msg![env; picker_delegate respondsToSelector:sel];
                        if responds {
                            let peer_str = ns_string::from_rust_string(env, peer_alias);
                            log!(
                                "[GKPeerPickerController] connected peer {:?} on session {:?}",
                                peer_str,
                                session
                            );
                            () = msg![env; picker_delegate peerPickerController:owner_picker didConnectPeer:peer_str toSession:session];
                            release(env, peer_str);
                        }
                        release(env, picker_delegate);
                        release(env, session);
                        release(env, owner_picker);
                    }
                } else if delegate != nil {
                    retain(env, session);
                    retain(env, delegate);
                    let sel = env.objc.register_host_selector(
                        "session:peer:didChangeState:".to_string(),
                        &mut env.mem,
                    );
                    let responds: bool = msg![env; delegate respondsToSelector:sel];
                    if responds {
                        let peer_str = ns_string::from_rust_string(env, peer_alias);
                        () = msg![env; delegate session:session peer:peer_str didChangeState:GKPeerStateConnected];
                        release(env, peer_str);
                    }
                    release(env, delegate);
                    release(env, session);
                }
            }
            Event::Data { from, bytes } | Event::UnreliableData { from, bytes } => {
                if bytes.len() >= 5 && &bytes[..4] == GKS_MAGIC {
                    match bytes[4] {
                        GKS_KIND_HELLO => {
                            if let Ok(name) = std::str::from_utf8(&bytes[5..]) {
                                if let Some(info) = env
                                    .objc
                                    .borrow_mut::<GKSessionHostObject>(session)
                                    .peers
                                    .get_mut(&from)
                                {
                                    info.display_name = name.to_string();
                                }
                            }
                        }
                        GKS_KIND_DATA => {
                            deliver_data_packet(env, session, from, bytes[5..].to_vec());
                        }
                        _ => {}
                    }
                }
            }
            Event::PeerDisconnected { peer, reason } => {
                log!(
                    "[GKSession] peer {} disconnected: {:?}",
                    alias(peer),
                    reason
                );
                let (peer_alias, delegate) = {
                    let host = env.objc.borrow_mut::<GKSessionHostObject>(session);
                    let pa = if let Some(info) = host.peers.get_mut(&peer) {
                        info.state = GKPeerStateDisconnected;
                        info.alias.clone()
                    } else {
                        alias(peer)
                    };
                    (pa, host.delegate)
                };
                if delegate != nil {
                    retain(env, session);
                    retain(env, delegate);
                    let sel = env.objc.register_host_selector(
                        "session:peer:didChangeState:".to_string(),
                        &mut env.mem,
                    );
                    let responds: bool = msg![env; delegate respondsToSelector:sel];
                    if responds {
                        let peer_str = ns_string::from_rust_string(env, peer_alias);
                        () = msg![env; delegate session:session peer:peer_str didChangeState:GKPeerStateDisconnected];
                        release(env, peer_str);
                    }
                    release(env, delegate);
                    release(env, session);
                }
            }
            Event::Stopped(reason) => {
                log!("[GKSession] transport stopped: {:?}", reason);
                stop_session_networking(env, session, true);
                break;
            }
            Event::Error { peer, reason } => {
                log!(
                    "[GKSession] transport error (peer={:?}): {:?}",
                    peer.map(alias),
                    reason
                );
            }
            Event::Listening(_) | Event::Joined { .. } | Event::Roster(_) => {}
        }
    }
}

fn pump_picker(env: &mut Environment, picker: id) {
    let timed_out = {
        let host = env.objc.borrow::<GKPeerPickerControllerHostObject>(picker);
        host.visible && host.deadline.is_some_and(|d| Instant::now() >= d)
    };
    if !timed_out {
        return;
    }
    log!(
        "[GKPeerPickerController] no LAN peer found before timeout; cancelling {:?}",
        picker
    );
    let (delegate, session) = {
        let host = env
            .objc
            .borrow_mut::<GKPeerPickerControllerHostObject>(picker);
        host.visible = false;
        host.deadline = None;
        let session = std::mem::replace(&mut host.session, nil);
        (host.delegate, session)
    };
    unregister_active_picker(env, picker);
    if session != nil {
        env.objc
            .borrow_mut::<GKSessionHostObject>(session)
            .owner_picker = nil;
        stop_session_networking(env, session, false);
        release(env, session);
    }
    if delegate != nil {
        retain(env, picker);
        retain(env, delegate);
        let sel = env
            .objc
            .register_host_selector("peerPickerControllerDidCancel:".to_string(), &mut env.mem);
        let responds: bool = msg![env; delegate respondsToSelector:sel];
        if responds {
            () = msg![env; delegate peerPickerControllerDidCancel:picker];
        }
        release(env, delegate);
        release(env, picker);
    }
}

pub(super) fn pump(env: &mut Environment) {
    if env.framework_state.game_kit.sessions.pumping {
        return;
    }
    let sessions = env
        .framework_state
        .game_kit
        .sessions
        .active_sessions
        .clone();
    let pickers = env.framework_state.game_kit.sessions.active_pickers.clone();
    if sessions.is_empty() && pickers.is_empty() {
        return;
    }
    env.framework_state.game_kit.sessions.pumping = true;
    for session in sessions {
        if env
            .framework_state
            .game_kit
            .sessions
            .active_sessions
            .contains(&session)
        {
            pump_session(env, session);
        }
    }
    for picker in pickers {
        if env
            .framework_state
            .game_kit
            .sessions
            .active_pickers
            .contains(&picker)
        {
            pump_picker(env, picker);
        }
    }
    env.framework_state.game_kit.sessions.pumping = false;
}

pub const CLASSES: ClassExports = objc_classes! {

(env, this, _cmd);

@implementation GKSession: NSObject

+ (id)allocWithZone:(NSZonePtr)_zone {
    let local_player = env
        .options
        .gamekit_player_id
        .unwrap_or_else(PlayerId::random);
    let peer_id = ns_string::from_rust_string(env, alias(local_player));
    let host_object = Box::new(GKSessionHostObject {
        session_id: nil,
        display_name: nil,
        peer_id,
        session_mode: GKSessionModePeer,
        delegate: nil,
        data_handler: nil,
        data_context: MutVoidPtr::null(),
        available: false,
        disconnect_timeout: 20.0,
        local_player,
        rooms: rooms::State::default(),
        transport: None,
        started: false,
        peers: BTreeMap::new(),
        pending_rx: VecDeque::new(),
        owner_picker: nil,
    });
    env.objc.alloc_object(this, host_object, &mut env.mem)
}

- (id)initWithSessionID:(id)session_id // NSString*
            displayName:(id)display_name // NSString*
            sessionMode:(NSInteger)session_mode {
    let session_id: id = msg![env; session_id copy];
    let display_name: id = if display_name != nil {
        msg![env; display_name copy]
    } else {
        ns_string::from_rust_string(env, "iPhone".to_string())
    };
    let host_object = env.objc.borrow_mut::<GKSessionHostObject>(this);
    host_object.session_id = session_id;
    host_object.display_name = display_name;
    host_object.session_mode = session_mode;
    this
}

- (())dealloc {
    stop_session_networking(env, this, false);
    let (session_id, display_name, peer_id) = {
        let host = env.objc.borrow::<GKSessionHostObject>(this);
        (host.session_id, host.display_name, host.peer_id)
    };
    release(env, session_id);
    release(env, display_name);
    release(env, peer_id);
    env.objc.dealloc_object(this, &mut env.mem);
}

- (id)delegate {
    env.objc.borrow::<GKSessionHostObject>(this).delegate
}
- (())setDelegate:(id)delegate {
    env.objc.borrow_mut::<GKSessionHostObject>(this).delegate = delegate;
}

- (bool)isAvailable {
    env.objc.borrow::<GKSessionHostObject>(this).available
}
- (())setAvailable:(bool)available {
    env.objc.borrow_mut::<GKSessionHostObject>(this).available = available;
    if available {
        start_session_networking(env, this, crate::transport::MAX_PLAYERS);
    } else if let Some(transport) = &env.objc.borrow::<GKSessionHostObject>(this).transport {
        let _ = transport.set_accepting_players(false);
    }
}

- (NSTimeInterval)disconnectTimeout {
    env.objc.borrow::<GKSessionHostObject>(this).disconnect_timeout
}
- (())setDisconnectTimeout:(NSTimeInterval)timeout {
    env.objc.borrow_mut::<GKSessionHostObject>(this).disconnect_timeout = timeout;
}

- (id)sessionID {
    env.objc.borrow::<GKSessionHostObject>(this).session_id
}
- (id)displayName {
    env.objc.borrow::<GKSessionHostObject>(this).display_name
}
- (id)peerID {
    env.objc.borrow::<GKSessionHostObject>(this).peer_id
}
- (NSInteger)sessionMode {
    env.objc.borrow::<GKSessionHostObject>(this).session_mode
}

- (())setDataReceiveHandler:(id)handler
                withContext:(MutVoidPtr)context {
    {
        let host = env.objc.borrow_mut::<GKSessionHostObject>(this);
        host.data_handler = handler;
        host.data_context = context;
    }
    if handler != nil {
        flush_pending_rx(env, this);
    }
}

- (id)displayNameForPeer:(id)peer_id { // NSString*
    if peer_id == nil {
        return nil;
    }
    let query = ns_string::to_rust_string(env, peer_id).into_owned();
    let found = env
        .objc
        .borrow::<GKSessionHostObject>(this)
        .peers
        .values()
        .find(|p| p.alias == query)
        .map(|p| p.display_name.clone());
    let name = found.unwrap_or(query);
    let s = ns_string::from_rust_string(env, name);
    autorelease(env, s)
}

- (id)peersWithConnectionState:(NSInteger)state { // NSArray*
    let matching: Vec<String> = env
        .objc
        .borrow::<GKSessionHostObject>(this)
        .peers
        .values()
        .filter(|p| p.state == state)
        .map(|p| p.alias.clone())
        .collect();
    let items: Vec<id> = matching
        .into_iter()
        .map(|a| ns_string::from_rust_string(env, a))
        .collect();
    let arr = ns_array::from_vec(env, items);
    autorelease(env, arr)
}

- (())connectToPeer:(id)peer_id // NSString*
        withTimeout:(NSTimeInterval)_timeout {
    log!("TODO: [(GKSession*){:?} connectToPeer:{:?} withTimeout:]", this, peer_id);
}
- (())cancelConnectToPeer:(id)_peer_id {
}
- (bool)acceptConnectionFromPeer:(id)_peer_id
                           error:(MutPtr<id>)error { // NSError**
    if !error.is_null() {
        env.mem.write(error, nil);
    }
    true
}
- (())denyConnectionFromPeer:(id)_peer_id {
}

- (bool)sendData:(id)data // NSData*
         toPeers:(id)peers // NSArray*
    withDataMode:(NSInteger)mode
           error:(MutPtr<id>)error { // NSError**
    let mut targets = Vec::new();
    if peers != nil {
        let count: NSUInteger = msg![env; peers count];
        let mut wanted = Vec::with_capacity(count as usize);
        for i in 0..count {
            let item: id = msg![env; peers objectAtIndex:i];
            if item != nil {
                wanted.push(ns_string::to_rust_string(env, item).into_owned());
            }
        }
        let host = env.objc.borrow::<GKSessionHostObject>(this);
        for w in wanted {
            if let Some((&pid, _)) = host
                .peers
                .iter()
                .find(|(_, info)| info.alias == w && info.state == GKPeerStateConnected)
            {
                targets.push(pid);
            }
        }
    }
    send_payload_to_peers(env, this, targets, data, mode, error)
}
- (bool)sendDataToAllPeers:(id)data // NSData*
              withDataMode:(NSInteger)mode
                     error:(MutPtr<id>)error { // NSError**
    let targets: Vec<PlayerId> = env
        .objc
        .borrow::<GKSessionHostObject>(this)
        .peers
        .iter()
        .filter(|(_, info)| info.state == GKPeerStateConnected)
        .map(|(&pid, _)| pid)
        .collect();
    send_payload_to_peers(env, this, targets, data, mode, error)
}

- (())disconnectPeerFromAllPeers:(id)peer_id {
    let _ = peer_id;
    stop_session_networking(env, this, true);
}
- (())disconnectFromAllPeers {
    stop_session_networking(env, this, true);
}

@end

@implementation GKPeerPickerController: NSObject

+ (id)allocWithZone:(NSZonePtr)_zone {
    let host_object = Box::new(GKPeerPickerControllerHostObject {
        delegate: nil,
        connection_types_mask: GKPeerPickerConnectionTypeNearby,
        visible: false,
        session: nil,
        deadline: None,
    });
    env.objc.alloc_object(this, host_object, &mut env.mem)
}

- (())dealloc {
    unregister_active_picker(env, this);
    let session = env
        .objc
        .borrow_mut::<GKPeerPickerControllerHostObject>(this)
        .session;
    if session != nil {
        let owner = env.objc.borrow::<GKSessionHostObject>(session).owner_picker;
        if owner == this {
            env.objc
                .borrow_mut::<GKSessionHostObject>(session)
                .owner_picker = nil;
        }
        release(env, session);
    }
    env.objc.dealloc_object(this, &mut env.mem);
}

- (id)delegate {
    env.objc.borrow::<GKPeerPickerControllerHostObject>(this).delegate
}
- (())setDelegate:(id)delegate {
    env.objc
        .borrow_mut::<GKPeerPickerControllerHostObject>(this)
        .delegate = delegate;
}

- (NSUInteger)connectionTypesMask {
    env.objc
        .borrow::<GKPeerPickerControllerHostObject>(this)
        .connection_types_mask
}
- (())setConnectionTypesMask:(NSUInteger)mask {
    env.objc
        .borrow_mut::<GKPeerPickerControllerHostObject>(this)
        .connection_types_mask = mask;
}

- (bool)isVisible {
    env.objc.borrow::<GKPeerPickerControllerHostObject>(this).visible
}

- (())show {
    if !env.options.network_access {
        log!(
            "TODO: [(GKPeerPickerController*){:?} show]: network access is disabled; cancelling asynchronously",
            this
        );
        env.objc
            .borrow_mut::<GKPeerPickerControllerHostObject>(this)
            .visible = true;
        let sel = env
            .objc
            .register_host_selector("PomeHLECancelPeerPicker".to_string(), &mut env.mem);
        () = msg![env; this performSelector:sel withObject:nil afterDelay:0.0f64];
        return;
    }

    let delegate = env.objc.borrow::<GKPeerPickerControllerHostObject>(this).delegate;
    let session: id = if delegate != nil {
        let sel = env.objc.register_host_selector(
            "peerPickerController:sessionForConnectionType:".to_string(),
            &mut env.mem,
        );
        let responds: bool = msg![env; delegate respondsToSelector:sel];
        if responds {
            msg![env; delegate peerPickerController:this sessionForConnectionType:GKPeerPickerConnectionTypeNearby]
        } else {
            nil
        }
    } else {
        nil
    };
    let session: id = if session != nil {
        retain(env, session);
        session
    } else {
        let s: id = msg_class![env; GKSession alloc];
        let sid = ns_string::from_rust_string(env, env.bundle.bundle_identifier().to_string());
        let s: id = msg![env; s initWithSessionID:sid displayName:nil sessionMode:GKSessionModePeer];
        release(env, sid);
        s
    };

    let timeout = env.options.gamekit_timeout;
    let old_session = {
        let host = env
            .objc
            .borrow_mut::<GKPeerPickerControllerHostObject>(this);
        host.visible = true;
        host.deadline = Some(Instant::now() + timeout);
        std::mem::replace(&mut host.session, session)
    };
    if old_session != nil {
        release(env, old_session);
    }
    env.objc
        .borrow_mut::<GKSessionHostObject>(session)
        .owner_picker = this;
    register_active_picker(env, this);
    start_session_networking(env, session, 2);
}

- (())PomeHLECancelPeerPicker {
    let (was_visible, delegate) = {
        let host = env
            .objc
            .borrow_mut::<GKPeerPickerControllerHostObject>(this);
        let was_visible = host.visible;
        host.visible = false;
        host.deadline = None;
        (was_visible, host.delegate)
    };
    unregister_active_picker(env, this);
    if !was_visible || delegate == nil {
        return;
    }
    let cancel_sel = env
        .objc
        .register_host_selector("peerPickerControllerDidCancel:".to_string(), &mut env.mem);
    let responds: bool = msg![env; delegate respondsToSelector:cancel_sel];
    if responds {
        () = msg![env; delegate peerPickerControllerDidCancel:this];
    }
}

- (())dismiss {
    unregister_active_picker(env, this);
    let session = {
        let host = env
            .objc
            .borrow_mut::<GKPeerPickerControllerHostObject>(this);
        host.visible = false;
        host.deadline = None;
        std::mem::replace(&mut host.session, nil)
    };
    if session != nil {
        let owner = env.objc.borrow::<GKSessionHostObject>(session).owner_picker;
        if owner == this {
            env.objc
                .borrow_mut::<GKSessionHostObject>(session)
                .owner_picker = nil;
        }
        release(env, session);
    }
}

@end

@implementation GKSessionDelegate: NSObject
// TODO
@end

};
