//! NNDesk transport layer adapter crate: four-plane multiplexed QUIC endpoint on Iroh 1.5, LAN mDNS
//! discovery,
//! multi-display GoP slot isolation, TUN-hijack-resistant network environment sniffing and
//! AIMD/GCC-Lite adaptive bitrate control.
//!
//! @author kongweiguang

pub mod abr;
pub mod abr_config;
pub(crate) mod abr_eval;
pub mod bulk_stream;
mod control_cutover;
pub mod control_decode;
mod control_ingress;
pub(crate) mod control_plane;
mod control_writer;
pub mod diag_executor;
pub(crate) mod diag_router;
pub mod discovery;
pub mod endpoint;
pub(crate) mod endpoint_builder;
pub(crate) mod endpoint_config;
pub(crate) mod endpoint_port;
pub mod external_addr_maintainer;
pub mod force_relay;
pub mod multiplexer;
pub(crate) mod multiplexer_peer;
mod multiplexer_sidecar;
pub mod net_env;
pub(crate) mod net_env_mdns;
pub(crate) mod net_env_probe;
pub mod oob_punch_engine;
pub mod oob_punch_wire;
pub mod oob_quic_sidecar;
pub mod p2p_upgrade_actor;
mod p2p_upgrade_round;
pub mod path_addr;
pub mod proxy;
pub mod quic_adapter;
pub(crate) mod relay_policy_utils;
pub mod stats;
pub mod stats_rtt_window;
pub mod stun;
pub(crate) mod stun_wire;
pub(crate) mod ticket_addr;
pub mod udp_socket;
pub mod video_backpressure_hub;
pub mod video_display_hub;
mod video_epoch;
pub mod video_gop_stream;
pub mod video_idr_demand;
pub mod video_incoming_queue;
pub(crate) mod video_incoming_slot;
pub mod video_plane;
pub mod video_queue;
pub mod video_receiver;
pub mod video_sender;
pub mod video_sender_recovery;
#[cfg(feature = "webrtc-host")]
pub mod webrtc_host_bridge;
#[cfg(feature = "webrtc-host")]
pub(crate) mod webrtc_host_channel_io;
#[cfg(feature = "webrtc-host")]
pub(crate) mod webrtc_host_ice;
#[cfg(feature = "webrtc-host")]
pub(crate) mod webrtc_host_loop;
#[cfg(feature = "webrtc-host")]
pub(crate) mod webrtc_media_gate;
#[cfg(feature = "webrtc-host")]
pub(crate) mod webrtc_reliable_queue;

pub use abr::{
    AbrAdjustmentReason, AbrConfig, AbrController, AbrDecision, AbrLinkActivity, AbrSample,
    CongestionLevel, initial_bitrate_for_path,
};
pub use bulk_stream::{BULK_WRITE_SLICE_BYTES, IrohBulkStream};
pub use control_decode::{
    ControlFrameDecode, decode_control_frame_tolerant, decode_varint_u32, encode_varint_u32,
    known_control_variant_count,
};
pub use diag_executor::{
    DEFAULT_DIAG_DOWNLINK_CHUNK_BYTES, DEFAULT_DIAG_DOWNLINK_CHUNKS, DEFAULT_DIAG_RTT_PROBES,
    DEFAULT_DIAG_TOTAL_BUDGET, DEFAULT_DIAG_UPLINK_CHUNK_BYTES, DEFAULT_DIAG_UPLINK_CHUNKS,
    DiagProbeReply, DiagProbeRouter, LinkDiagExecConfig, build_diag_probe_response,
    classify_link_path_mode, run_live_session_diagnostics, run_standalone_link_diagnostics,
};
pub use discovery::{
    LanDiscoveryConfig, MdnsLanDiscovery, NNDESK_MDNS_SERVICE_NAME,
    build_peer_address_from_endpoint, build_share_ticket, decode_mdns_user_data,
    encode_mdns_user_data, parse_share_ticket, peer_address_to_endpoint_addr,
    resolve_effective_dial_target,
};
pub use endpoint::{
    CustomRelayHint, EndpointConfig, IrohTransportEndpoint, PeerConnectOptions, QadState,
    RelayConnectionSnapshot, ValidatedRelayMode, build_custom_relay_config,
    diagnose_connect_failure, inspect_relay_connection, normalize_relay_key,
    parse_relay_policy_urls, validate_relay_policy,
};
pub use endpoint_builder::{
    DEFAULT_QUIC_INITIAL_RTT, default_congestion_controller_factory, should_probe_domestic_stun,
};
pub use force_relay::{
    FORCE_RELAY_VIOLATION_CLOSE_CODE, ForceRelayPathSample, ForceRelayPathVerdict, RelayOnlyGuard,
    RelayOnlyState, build_force_relay_connect_options, build_force_relay_endpoint_addr,
    build_force_relay_quic_transport_config, classify_force_relay_connection,
    classify_force_relay_paths, resolve_force_relay_url,
};
pub use multiplexer::IrohPeerTransport;
pub use net_env::{
    COMMON_LOCAL_PROXY_PORTS, InterfaceAddrSample, LOCAL_PROXY_PROBE_TIMEOUT, LocalNetEnvProbe,
    collect_os_interface_samples, detect_local_interface_env, detect_local_network_env,
    detect_local_proxy_listener, direct_addr_priority, inspect_interface_samples,
    is_cloudflare_no_qad_relay, is_native_global_ipv6, is_tun_adapter_name, is_tun_fake_ipv4,
    is_tun_virtual_ip, is_tun_virtual_ipv6, is_unusable_direct_ip, is_virtual_adapter_name,
    local_global_ipv6s, local_private_ipv4s, mdns_ipv4s_from_samples,
    probe_proxy_ports_with_timeout, probe_relay_disables_qad, rank_global_ipv6_from_samples,
    rank_private_ipv4_from_samples, sanitize_direct_socket_addrs, shares_ipv4_lan_subnet,
};
pub use nndesk_application::ports::transport::{
    BulkStream, DEFAULT_VIDEO_BACKPRESSURE_LAG_THRESHOLD, DiscoveredLanPeer, IncomingVideoFrame,
    LanDiscovery, PeerAddress, PeerConnectionStats, PeerTransport, RelayPolicy, TransportEndpoint,
    VideoSendBackpressureToken,
};
pub use proxy::{normalize_http_proxy_url, parse_windows_proxy_server, resolve_system_http_proxy};
pub use stats::{
    BASELINE_MIN_RTT_WINDOW, ConnectionPathSnapshot, IpAddressScope, SHORT_MIN_RTT_WINDOW,
    SlidingMinRttTracker, aggregate_sliding_loss_pct, classify_ip_address_scope,
    classify_ip_path_kind, common_prefix_bits, compute_window_loss_pct,
    duration_to_ceil_millis_u32, duration_to_millis_f32, effective_path_packet_counters,
    format_display_ip, has_lan_direct_addr, inspect_connection_path, is_cgnat_shared_ipv4,
    select_local_display_ip, select_local_display_ip_for_remote, smooth_rtt_jitter_ms,
};
pub use stun::{
    DEFAULT_DOMESTIC_STUN_SERVERS, FALLBACK_OVERSEAS_STUN_SERVERS, StunNatProbeResult,
    StunNatTopology, StunServerObservation, StunTopologyProbe, build_stun_binding_request,
    classify_stun_topology, classify_stun_topology_with_reachability, parse_stun_binding_response,
    probe_domestic_stun_mapping, probe_stun_holding_socket_with_custom, probe_stun_on_socket,
    probe_stun_on_socket_with_extra, probe_stun_on_socket_with_tcp_targets, probe_stun_topology,
    probe_stun_topology_with_servers, select_cone_external_addr,
};
pub use udp_socket::{
    bind_resilient_udp_socket, disable_udp_connreset, is_transient_udp_recv_error,
    restore_unicast_ttl, try_get_unicast_ttl, try_set_low_ttl,
};
pub use video_display_hub::{
    DISPLAY_SLOT_IDLE_RETIRE, DisplayIdrNeededCallback, DisplaySlotBackpressureHandle,
    MAX_SEND_DISPLAY_SLOTS, VideoDisplayBackpressureHub,
};
pub use video_gop_stream::{
    DrainingGopAdjudication, GopStreamEstimator, MIN_GOP_DRAIN_RATE_BYTES_PER_SEC,
    decide_gop_termination, estimate_gop_drain_rate_bps,
};
pub use video_queue::{
    DEFAULT_MAX_PENDING_VIDEO_FRAMES, DEFAULT_VIDEO_FRAME_TIMEOUT, QueuedVideoFrame,
    SenderDequeueOutcome, SenderQueueMaintenance, VideoFrameBacklog, VideoQueueConfig,
    VideoQueueMetrics,
};
pub use video_receiver::{
    IncomingVideoQueue, MAX_BUFFERED_FRAMES_PER_DISPLAY, MAX_TRACKED_DISPLAYS,
    VideoGopStreamOutcome, VideoRecvEvent, is_read_exact_stream_reset, read_video_gop_stream,
    run_video_receiver, salvage_partial_header_attribution,
};
pub use video_sender::{
    IDR_CALLBACK_THROTTLE, IDR_STALL_REMINDER_INTERVAL, IdrNeededCallback, SenderIdrDemandState,
    VIDEO_RESET_ERROR_CODE, VideoWriteGuard, VideoWriteOutcome, execute_guarded_video_write,
    in_flight_budget_for_link, run_video_sender,
};
pub use video_sender_recovery::{
    SenderDeferredOutcome, SenderFrameSelection, SenderRecoveryCoordinator,
};
#[cfg(feature = "webrtc-host")]
pub use webrtc_host_bridge::{
    VideoChunkFeedOutcome, WEBRTC_HARD_NEGOTIATION_TIMEOUT, WEBRTC_INITIAL_VIDEO_HOLD,
    WEBRTC_MEDIA_BACKPRESSURE_BYTES, WEBRTC_RELIABLE_HIGH_WATER_BYTES,
    WEBRTC_RELIABLE_LOW_WATER_BYTES, WEBRTC_RELIABLE_QUEUE_MAX_BYTES,
    WEBRTC_SCTP_MAX_BUFFERED_BYTES, WEBRTC_SOFT_FALLBACK_TIMEOUT, WebRtcHostBridge,
    WebRtcHostBridgeConfig, WebRtcInboundEvent, WebRtcVideoRxGate, add_standard_offer_channels,
    media_pr_sctp_channel_config, ordered_reliable_channel_config,
};

/// Returns the protocol ALPN identifier frozen by the transport layer, for the composition root and
/// tests to confirm the wire contract version.
pub fn protocol_alpn() -> &'static [u8] {
    nndesk_protocol::PROTOCOL_ALPN
}
