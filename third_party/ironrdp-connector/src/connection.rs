use core::mem;
use core::net::SocketAddr;
use std::borrow::Cow;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use ironrdp_core::{Encode, WriteBuf, decode, encode_vec};
use ironrdp_pdu::rdp::headers::{BASIC_SECURITY_HEADER_SIZE, BasicSecurityHeaderFlags};
use ironrdp_pdu::rdpsec::{
    RdpSecurity, SEC_CLIENT_RANDOM, SEC_ENCRYPT, SEC_INFO_PKT, SEC_LICENSE_ENCRYPT_SC, SEC_LICENSE_PKT,
    SharedSecurity, encrypt_client_random, server_public_key_der,
};
use ironrdp_pdu::x224::X224;
use ironrdp_pdu::{PduHint, gcc, mcs, nego, rdp};
use ironrdp_svc::{StaticChannelSet, StaticVirtualChannel, SvcClientProcessor};
use rand::RngCore as _;
use tracing::{debug, error, info, warn};

use crate::channel_connection::{ChannelConnectionSequence, ChannelConnectionState};
use crate::connection_activation::{
    ConnectionActivationFactory, ConnectionActivationSequence, ConnectionActivationState,
};
use crate::license_exchange::{LicenseExchangeSequence, NoopLicenseCache};
use crate::{
    Config, ConnectorError, ConnectorErrorExt as _, ConnectorErrorKind, ConnectorResult, DesktopSize,
    NegotiationFailure, Sequence, State, Written, custom_err, encode_x224_packet, general_err, reason_err,
};

/// Size of the Basic Security Header carried by a connect-time Auto-Detect
/// payload when its type bits have not been moved into a Standard RDP Security
/// envelope. It is still part of the bandwidth byte count ([MS-RDPBCGR]
/// 2.2.14.1.3 / 2.2.14.1.4).
const AUTO_DETECT_HEADER_LEN: u32 = 8;
/// A bandwidth measurement window shorter than 1 ms is reported as 1 ms.
const UNMEASURABLE_INTERVAL_MS: u32 = 1;

/// Length counted towards a connect-time bandwidth measurement: the payload
/// itself plus the 8-byte Auto-Detect header ([MS-RDPBCGR] 3.2.5.14).
fn counted_len(payload_len: usize) -> u32 {
    u32::try_from(payload_len)
        .unwrap_or(u32::MAX)
        .saturating_add(AUTO_DETECT_HEADER_LEN)
}

#[derive(Debug)]
pub struct ConnectionResult {
    pub io_channel_id: u16,
    pub user_channel_id: u16,
    /// MCS channel ID of the message channel, when one was negotiated.
    pub message_channel_id: Option<u16>,
    pub share_id: u32,
    pub static_channels: StaticChannelSet,
    pub desktop_size: DesktopSize,
    pub enable_server_pointer: bool,
    pub pointer_software_rendering: bool,
    /// Factory for producing connection activation sequences.
    ///
    /// Used to drive the [Deactivation-Reactivation Sequence] when a Server Deactivate All PDU is
    /// received: produce a fresh sequence, drive it to completion, then drop it.
    ///
    /// [Deactivation-Reactivation Sequence]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpbcgr/dfc234ce-481a-4674-9a5d-2a7bafb14432
    pub activation_factory: ConnectionActivationFactory,
    /// The bulk compression type that was negotiated, if any.
    pub compression_type: Option<rdp::client_info::CompressionType>,
    /// Standard RDP Security cryptor, when the PROTOCOL_RDP data path was
    /// negotiated with an encryption method. The key streams inside are already
    /// positioned past everything the connection sequence exchanged and remain
    /// authoritative for the rest of the session (slow-path and fast-path).
    pub security: Option<SharedSecurity>,
}

#[derive(Default, Debug)]
#[non_exhaustive]
pub enum ClientConnectorState {
    #[default]
    Consumed,

    ConnectionInitiationSendRequest,
    ConnectionInitiationWaitConfirm {
        requested_protocol: nego::SecurityProtocol,
    },
    EnhancedSecurityUpgrade {
        selected_protocol: nego::SecurityProtocol,
    },
    Credssp {
        selected_protocol: nego::SecurityProtocol,
    },
    BasicSettingsExchangeSendInitial {
        selected_protocol: nego::SecurityProtocol,
    },
    BasicSettingsExchangeWaitResponse {
        connect_initial: mcs::ConnectInitial,
    },
    ChannelConnection {
        io_channel_id: u16,
        channel_connection: ChannelConnectionSequence,
    },
    SecureSettingsExchange {
        io_channel_id: u16,
        user_channel_id: u16,
    },
    ConnectTimeAutoDetection {
        io_channel_id: u16,
        user_channel_id: u16,
    },
    LicensingExchange {
        io_channel_id: u16,
        user_channel_id: u16,
        license_exchange: LicenseExchangeSequence,
    },
    MultitransportBootstrapping {
        io_channel_id: u16,
        user_channel_id: u16,
    },
    CapabilitiesExchange {
        connection_activation: ConnectionActivationSequence,
    },
    ConnectionFinalization {
        connection_activation: ConnectionActivationSequence,
    },
    Connected {
        result: ConnectionResult,
    },
}

impl State for ClientConnectorState {
    fn name(&self) -> &'static str {
        match self {
            Self::Consumed => "Consumed",
            Self::ConnectionInitiationSendRequest => "ConnectionInitiationSendRequest",
            Self::ConnectionInitiationWaitConfirm { .. } => "ConnectionInitiationWaitResponse",
            Self::EnhancedSecurityUpgrade { .. } => "EnhancedSecurityUpgrade",
            Self::Credssp { .. } => "Credssp",
            Self::BasicSettingsExchangeSendInitial { .. } => "BasicSettingsExchangeSendInitial",
            Self::BasicSettingsExchangeWaitResponse { .. } => "BasicSettingsExchangeWaitResponse",
            Self::ChannelConnection { .. } => "ChannelConnection",
            Self::SecureSettingsExchange { .. } => "SecureSettingsExchange",
            Self::ConnectTimeAutoDetection { .. } => "ConnectTimeAutoDetection",
            Self::LicensingExchange { .. } => "LicensingExchange",
            Self::MultitransportBootstrapping { .. } => "MultitransportBootstrapping",
            Self::CapabilitiesExchange {
                connection_activation, ..
            } => connection_activation.state().name(),
            Self::ConnectionFinalization {
                connection_activation, ..
            } => connection_activation.state().name(),
            Self::Connected { .. } => "Connected",
        }
    }

    fn is_terminal(&self) -> bool {
        matches!(self, Self::Connected { .. })
    }

    fn as_any(&self) -> &dyn core::any::Any {
        self
    }
}

#[derive(Debug)]
pub struct ClientConnector {
    pub config: Config,
    pub state: ClientConnectorState,
    /// The client address to be used in the Client Info PDU.
    pub client_addr: SocketAddr,
    pub static_channels: StaticChannelSet,
    /// Client Cluster Data (MS-RDPBCGR 2.2.1.3.1) sent in GCC when the
    /// connection follows a server handover (RDSTLS). `None` normally.
    cluster_data: Option<gcc::ClientClusterData>,
    /// MCS message channel ID assigned by the server, once negotiated.
    pub message_channel_id: Option<u16>,
    /// The server's GCC SC_SECURITY block, captured during the Basic Settings
    /// Exchange and consumed by the Secure Settings Exchange: it decides
    /// whether a Security Exchange PDU is sent and which encryption method
    /// arms the cryptor.
    server_security: Option<gcc::ServerSecurityData>,
    /// Standard RDP Security cryptor, armed when the Security Exchange PDU is
    /// sent. Every C2S PDU afterwards is wrapped in the security envelope and
    /// every S2C PDU decrypted before the state machine sees it; the handle
    /// also crosses into the [`ConnectionResult`].
    security: Option<SharedSecurity>,
    /// When the current connect-time bandwidth measurement started
    /// ([MS-RDPBCGR] 2.2.14.1.2). Kept across phases because the server may
    /// send the Payload/Stop PDUs after licensing or capability exchange.
    connect_time_bw_started_at: Option<Instant>,
    /// Bytes measured in the current connect-time bandwidth window,
    /// including the 8-byte Auto-Detect header for Payload/Stop PDUs.
    connect_time_bw_bytes: u32,
}

impl ClientConnector {
    pub fn new(config: Config, client_addr: SocketAddr) -> Self {
        Self {
            config,
            state: ClientConnectorState::ConnectionInitiationSendRequest,
            client_addr,
            static_channels: StaticChannelSet::new(),
            cluster_data: None,
            message_channel_id: None,
            server_security: None,
            security: None,
            connect_time_bw_started_at: None,
            connect_time_bw_bytes: 0,
        }
    }

    /// Attach Client Cluster Data sent in GCC (used when following a server
    /// handover with RDSTLS, so the server knows the redirected session ID).
    #[must_use]
    pub fn with_cluster_data(mut self, cluster_data: gcc::ClientClusterData) -> Self {
        self.cluster_data = Some(cluster_data);
        self
    }

    #[must_use]
    pub fn with_static_channel<T>(mut self, channel: T) -> Self
    where
        T: SvcClientProcessor + 'static,
    {
        self.static_channels.insert(channel);
        self
    }

    pub fn attach_static_channel<T>(&mut self, channel: T)
    where
        T: SvcClientProcessor + 'static,
    {
        self.static_channels.insert(channel);
    }

    pub fn get_static_channel_processor<T>(&mut self) -> Option<&T>
    where
        T: SvcClientProcessor + 'static,
    {
        self.static_channels
            .get_by_type::<T>()
            .and_then(|channel| channel.channel_processor_downcast_ref())
    }

    pub fn get_static_channel_processor_mut<T>(&mut self) -> Option<&mut T>
    where
        T: SvcClientProcessor + 'static,
    {
        self.static_channels
            .get_by_type_mut::<T>()
            .and_then(|channel| channel.channel_processor_downcast_mut())
    }

    pub fn should_perform_security_upgrade(&self) -> bool {
        matches!(self.state, ClientConnectorState::EnhancedSecurityUpgrade { .. })
    }

    /// # Panics
    ///
    /// Panics if state is not [ClientConnectorState::EnhancedSecurityUpgrade].
    pub fn mark_security_upgrade_as_done(&mut self) {
        assert!(self.should_perform_security_upgrade());
        self.step(&[], &mut WriteBuf::new()).expect("transition to next state");
        debug_assert!(!self.should_perform_security_upgrade());
    }

    pub fn should_perform_credssp(&self) -> bool {
        matches!(self.state, ClientConnectorState::Credssp { .. })
    }

    /// # Panics
    ///
    /// Panics if state is not [ClientConnectorState::Credssp].
    pub fn mark_credssp_as_done(&mut self) {
        assert!(self.should_perform_credssp());
        let res = self.step(&[], &mut WriteBuf::new()).expect("transition to next state");
        debug_assert!(!self.should_perform_credssp());
        assert_eq!(res, Written::Nothing);
    }
}

fn advance_licensing_exchange(
    mut license_exchange: LicenseExchangeSequence,
    io_channel_id: u16,
    user_channel_id: u16,
    input: &[u8],
    output: &mut WriteBuf,
) -> ConnectorResult<(Written, ClientConnectorState)> {
    let written = license_exchange.step(input, output)?;

    let next_state = if license_exchange.state.is_terminal() {
        ClientConnectorState::MultitransportBootstrapping {
            io_channel_id,
            user_channel_id,
        }
    } else {
        ClientConnectorState::LicensingExchange {
            io_channel_id,
            user_channel_id,
            license_exchange,
        }
    };

    Ok((written, next_state))
}

impl Sequence for ClientConnector {
    fn next_pdu_hint(&self) -> Option<&dyn PduHint> {
        match &self.state {
            ClientConnectorState::Consumed => None,
            ClientConnectorState::ConnectionInitiationSendRequest => None,
            ClientConnectorState::ConnectionInitiationWaitConfirm { .. } => Some(&ironrdp_pdu::X224_HINT),
            ClientConnectorState::EnhancedSecurityUpgrade { .. } => None,
            ClientConnectorState::Credssp { .. } => None,
            ClientConnectorState::BasicSettingsExchangeSendInitial { .. } => None,
            ClientConnectorState::BasicSettingsExchangeWaitResponse { .. } => Some(&ironrdp_pdu::X224_HINT),
            ClientConnectorState::ChannelConnection { channel_connection, .. } => channel_connection.next_pdu_hint(),
            ClientConnectorState::SecureSettingsExchange { .. } => None,
            ClientConnectorState::ConnectTimeAutoDetection { .. } => {
                // Wait for input only when a message channel was negotiated, so
                // we can receive connect-time auto-detect requests there. With a
                // message channel the server always sends a PDU next in this phase
                // (a connect-time Auto-Detect Request on the message channel, or
                // the first licensing PDU on the I/O channel), so waiting here
                // cannot stall. Without one, this state reads nothing and
                // transitions straight to licensing.
                if self.message_channel_id.is_some() {
                    Some(&ironrdp_pdu::X224_HINT)
                } else {
                    None
                }
            }
            ClientConnectorState::LicensingExchange { license_exchange, .. } => license_exchange.next_pdu_hint(),
            ClientConnectorState::MultitransportBootstrapping { .. } => None,
            ClientConnectorState::CapabilitiesExchange {
                connection_activation, ..
            } => connection_activation.next_pdu_hint(),
            ClientConnectorState::ConnectionFinalization {
                connection_activation, ..
            } => connection_activation.next_pdu_hint(),
            ClientConnectorState::Connected { .. } => None,
        }
    }

    fn state(&self) -> &dyn State {
        &self.state
    }

    fn step(&mut self, input: &[u8], output: &mut WriteBuf) -> ConnectorResult<Written> {
        // Standard RDP Security: recover the plaintext of an encrypted inbound
        // PDU before the state machine sees it. The cryptor is armed during
        // the Secure Settings Exchange, so every S2C PDU from licensing
        // onwards is decrypted here.
        let decrypted_input = self.decrypt_s2c_input(input)?;
        let input = decrypted_input.as_ref();

        // A PDU on the message channel is never a PDU these phases wait for on
        // the I/O channel (a licensing PDU or a Share Control PDU). Connect-time
        // Auto-Detection may run before licensing, during licensing, or while
        // capabilities/finalization are exchanged ([MS-RDPBCGR] 3.2.5.14):
        // demux by MCS channel first, answer Auto-Detect requests, and ignore
        // unrelated message-channel PDUs without disturbing the phase.
        let phase_user_channel_id = match &self.state {
            ClientConnectorState::ConnectTimeAutoDetection { user_channel_id, .. }
            | ClientConnectorState::LicensingExchange { user_channel_id, .. } => Some(*user_channel_id),
            ClientConnectorState::CapabilitiesExchange { connection_activation }
            | ClientConnectorState::ConnectionFinalization { connection_activation } => {
                Some(connection_activation.user_channel_id())
            }
            _ => None,
        };
        if let Some(user_channel_id) = phase_user_channel_id {
            if let Some(ctx) = self.message_channel_pdu(input) {
                return self.step_message_channel_pdu(ctx, user_channel_id, output);
            }
        }

        let (written, next_state) = match mem::take(&mut self.state) {
            // Invalid state
            ClientConnectorState::Consumed => {
                return Err(general_err!("connector sequence state is consumed (this is a bug)",));
            }

            //== Connection Initiation ==//
            // Exchange supported security protocols and a few other connection flags.
            ClientConnectorState::ConnectionInitiationSendRequest => {
                debug!("Connection Initiation");

                let mut security_protocol = nego::SecurityProtocol::empty();

                if self.config.enable_tls {
                    security_protocol.insert(nego::SecurityProtocol::SSL);
                }

                if self.config.enable_credssp {
                    // https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpbcgr/902b090b-9cb3-4efc-92bf-ee13373371e3
                    // The spec is stating that `PROTOCOL_SSL` "SHOULD" also be set when using `PROTOCOL_HYBRID`.
                    // > PROTOCOL_HYBRID (0x00000002)
                    // > Credential Security Support Provider protocol (CredSSP) (section 5.4.5.2).
                    // > If this flag is set, then the PROTOCOL_SSL (0x00000001) flag SHOULD also be set
                    // > because Transport Layer Security (TLS) is a subset of CredSSP.
                    // However, crucially, it’s not strictly required (not "MUST").
                    // Remotix advertises plain HYBRID, without HYBRID_EX: some
                    // xrdp/Red OS builds negotiate HYBRID_EX but then close the
                    // connection instead of sending Early User Auth Result.
                    // HYBRID still performs full NLA/CredSSP.
                    security_protocol.insert(nego::SecurityProtocol::HYBRID);
                }

                if security_protocol.is_standard_rdp_security() && !self.config.enable_standard_rdp_security {
                    return Err(reason_err!(
                        "Initiation",
                        "standard RDP security is not supported (set `enable_standard_rdp_security` to allow it)",
                    ));
                }

                let connection_request = nego::ConnectionRequest {
                    nego_data: self.config.request_data.clone().or_else(|| {
                        self.config
                            .credentials
                            .username()
                            .map(|username| nego::NegoRequestData::cookie(username.to_owned()))
                    }),
                    flags: nego::RequestFlags::empty(),
                    protocol: security_protocol,
                };

                debug!(message = ?connection_request, "Send");

                let written =
                    ironrdp_core::encode_buf(&X224(connection_request), output).map_err(ConnectorError::encode)?;

                (
                    Written::from_size(written)?,
                    ClientConnectorState::ConnectionInitiationWaitConfirm {
                        requested_protocol: security_protocol,
                    },
                )
            }
            ClientConnectorState::ConnectionInitiationWaitConfirm { requested_protocol } => {
                let connection_confirm = decode::<X224<nego::ConnectionConfirm>>(input)
                    .map_err(ConnectorError::decode)
                    .map(|p| p.0)?;

                debug!(message = ?connection_confirm, "Received");

                let (flags, selected_protocol) = match connection_confirm {
                    nego::ConnectionConfirm::Response { flags, protocol } => (flags, protocol),
                    nego::ConnectionConfirm::Failure { code } => {
                        error!(?code, "Received connection failure code");
                        return Err(ConnectorError::new(
                            "negotiation failure",
                            ConnectorErrorKind::Negotiation(NegotiationFailure::from(code)),
                        ));
                    }
                };

                info!(?selected_protocol, ?flags, "Server confirmed connection");

                if !selected_protocol.intersects(requested_protocol)
                    // PROTOCOL_RDP (standard RDP security) is represented by an
                    // empty flag set, so `intersects` is always false for it:
                    // accept the explicit standard-security negotiation instead.
                    && !(selected_protocol.is_standard_rdp_security() && requested_protocol.is_standard_rdp_security())
                {
                    return Err(reason_err!(
                        "Initiation",
                        "client advertised {requested_protocol}, but server selected {selected_protocol}",
                    ));
                }

                (
                    Written::Nothing,
                    ClientConnectorState::EnhancedSecurityUpgrade { selected_protocol },
                )
            }

            //== Upgrade to Enhanced RDP Security ==//
            // NOTE: we assume the selected protocol is never the standard RDP security (RC4).
            // User code should match this variant and perform the appropriate upgrade (TLS handshake, etc).
            ClientConnectorState::EnhancedSecurityUpgrade { selected_protocol } => {
                let next_state = if selected_protocol
                    .intersects(nego::SecurityProtocol::HYBRID | nego::SecurityProtocol::HYBRID_EX)
                {
                    debug!("Begin NLA using CredSSP");
                    ClientConnectorState::Credssp { selected_protocol }
                } else {
                    debug!("CredSSP is disabled, skipping NLA");
                    ClientConnectorState::BasicSettingsExchangeSendInitial { selected_protocol }
                };

                (Written::Nothing, next_state)
            }

            //== CredSSP ==//
            ClientConnectorState::Credssp { selected_protocol } => (
                Written::Nothing,
                ClientConnectorState::BasicSettingsExchangeSendInitial { selected_protocol },
            ),

            //== Basic Settings Exchange ==//
            // Exchange basic settings including Core Data, Security Data and Network Data.
            ClientConnectorState::BasicSettingsExchangeSendInitial { selected_protocol } => {
                debug!("Basic Settings Exchange");

                let client_gcc_blocks = create_gcc_blocks(
                    &self.config,
                    selected_protocol,
                    self.static_channels.values(),
                    self.cluster_data.as_ref(),
                )?;

                let connect_initial =
                    mcs::ConnectInitial::with_gcc_blocks(client_gcc_blocks).map_err(ConnectorError::decode)?;

                debug!(message = ?connect_initial, "Send");

                let written = encode_x224_packet(&connect_initial, output)?;

                (
                    Written::from_size(written)?,
                    ClientConnectorState::BasicSettingsExchangeWaitResponse { connect_initial },
                )
            }
            ClientConnectorState::BasicSettingsExchangeWaitResponse { connect_initial } => {
                let x224_payload = decode::<X224<crate::x224::X224Data<'_>>>(input)
                    .map_err(ConnectorError::decode)
                    .map(|p| p.0)?;
                let connect_response =
                    decode::<mcs::ConnectResponse>(x224_payload.data.as_ref()).map_err(ConnectorError::decode)?;

                debug!(message = ?connect_response, "Received");

                let client_gcc_blocks = connect_initial.conference_create_request.gcc_blocks();

                let server_gcc_blocks = connect_response.conference_create_response.into_gcc_blocks();

                if client_gcc_blocks.security == gcc::ClientSecurityData::no_security()
                    && server_gcc_blocks.security != gcc::ServerSecurityData::no_security()
                {
                    return Err(general_err!("can't satisfy server security settings"));
                }

                // Consumed by the Secure Settings Exchange: a non-empty
                // encryptionMethod turns on the Security Exchange PDU and arms
                // the cryptor; an empty one keeps the plaintext path.
                self.server_security = Some(server_gcc_blocks.security);

                self.message_channel_id = server_gcc_blocks
                    .message_channel
                    .as_ref()
                    .map(|data| data.mcs_message_channel_id);

                if server_gcc_blocks.multi_transport_channel.is_some() {
                    warn!("Unexpected MultiTransportChannelData GCC block (not supported)");
                }

                let static_channel_ids = server_gcc_blocks.network.channel_ids;
                let io_channel_id = server_gcc_blocks.network.io_channel;

                debug!(?static_channel_ids, io_channel_id);

                let zipped: Vec<_> = self
                    .static_channels
                    .type_ids()
                    .zip(static_channel_ids.iter().copied())
                    .collect();

                zipped.into_iter().for_each(|(channel, channel_id)| {
                    self.static_channels.attach_channel_id(channel, channel_id);
                });

                let skip_channel_join = server_gcc_blocks
                    .core
                    .optional_data
                    .early_capability_flags
                    .is_some_and(|c| c.contains(gcc::ServerEarlyCapabilityFlags::SKIP_CHANNELJOIN_SUPPORTED));

                (
                    Written::Nothing,
                    ClientConnectorState::ChannelConnection {
                        io_channel_id,
                        channel_connection: if skip_channel_join {
                            ChannelConnectionSequence::skip_channel_join()
                        } else {
                            let mut join_channel_ids = static_channel_ids;
                            join_channel_ids.extend(self.message_channel_id);
                            ChannelConnectionSequence::new(io_channel_id, join_channel_ids)
                        },
                    },
                )
            }

            //== Channel Connection ==//
            // Connect every individual channel.
            ClientConnectorState::ChannelConnection {
                io_channel_id,
                mut channel_connection,
            } => {
                debug!("Channel Connection");
                let written = channel_connection.step(input, output)?;

                let next_state = if let ChannelConnectionState::AllJoined { user_channel_id } = channel_connection.state
                {
                    debug_assert!(channel_connection.state.is_terminal());

                    ClientConnectorState::SecureSettingsExchange {
                        io_channel_id,
                        user_channel_id,
                    }
                } else {
                    ClientConnectorState::ChannelConnection {
                        io_channel_id,
                        channel_connection,
                    }
                };

                (written, next_state)
            }

            //== RDP Security Commencement ==//
            // When using standard RDP security (RC4), a Security Exchange PDU is
            // sent at this point (it is emitted together with the Client Info PDU
            // by the Secure Settings Exchange state below).
            //==============================//

            //== Secure Settings Exchange ==//
            // With Standard RDP Security: send the Security Exchange PDU (the
            // client random encrypted with the server's proprietary-certificate
            // public key) and arm the cryptor, then send the encrypted Client
            // Info PDU. Otherwise the Client Info PDU goes out in plaintext.
            ClientConnectorState::SecureSettingsExchange {
                io_channel_id,
                user_channel_id,
            } => {
                debug!("Secure Settings Exchange");

                let exchange_written = if let Some(server_security) = self
                    .server_security
                    .as_ref()
                    .filter(|s| !s.encryption_method.is_empty())
                {
                    let method = server_security.encryption_method;
                    let server_random = server_security.server_random.ok_or_else(|| {
                        general_err!("server security data carries no server random although encryption is on")
                    })?;

                    let mut client_random = [0u8; 32];
                    rand::rng().fill_bytes(&mut client_random);

                    let enc_rand = encrypt_client_random(&server_security.server_cert, &client_random)
                        .map_err(|e| custom_err!("Security Exchange", e))?;

                    // Security Exchange PDU, sent plaintext on the I/O channel.
                    // The `len + 8` field and the trailing 8 zero bytes reproduce
                    // the mstsc shape; the layout differs from the MS-RDPBCGR
                    // 2.2.6.1 description.
                    let mut exchange = Vec::with_capacity(16 + enc_rand.len());
                    exchange.extend_from_slice(&(SEC_CLIENT_RANDOM | SEC_LICENSE_ENCRYPT_SC).to_le_bytes());
                    exchange.extend_from_slice(&0u16.to_le_bytes());
                    exchange.extend_from_slice(&((enc_rand.len() as u32) + 8).to_le_bytes());
                    exchange.extend_from_slice(&enc_rand);
                    exchange.extend_from_slice(&[0u8; 8]);

                    let exchange_written =
                        self.encode_raw_send_data_request(user_channel_id, io_channel_id, exchange, output)?;

                    self.security = Some(Arc::new(Mutex::new(RdpSecurity::new(
                        &client_random,
                        &server_random,
                        method.bits(),
                    ))));

                    info!(
                        ?method,
                        written = exchange_written,
                        "Security Exchange PDU sent; Standard RDP Security cryptor armed"
                    );

                    Some(exchange_written)
                } else {
                    None
                };

                let client_info = create_client_info_pdu(&self.config, &self.client_addr);

                debug!(message = ?client_info, "Send");

                let info_written = self.secured_send_data_request_with_header(
                    io_channel_id,
                    user_channel_id,
                    io_channel_id,
                    SEC_INFO_PKT,
                    &client_info,
                    output,
                )?;

                // Both PDUs were encoded into the same output buffer; the
                // returned count must cover everything written into it, or the
                // driver truncates the Client Info mid-frame.
                let total_written = exchange_written.unwrap_or(0) + info_written;

                (
                    Written::from_size(total_written)?,
                    ClientConnectorState::ConnectTimeAutoDetection {
                        io_channel_id,
                        user_channel_id,
                    },
                )
            }

            //== Optional Connect-Time Auto-Detection ==//
            // NOTE: Message-channel Auto-Detect requests have already been
            // handled before the match; anything reaching this arm is the first
            // PDU on the I/O channel and starts the licensing exchange.
            ClientConnectorState::ConnectTimeAutoDetection {
                io_channel_id,
                user_channel_id,
            } => {
                let mut license_exchange = LicenseExchangeSequence::new(
                    io_channel_id,
                    self.config.credentials.username().unwrap_or("").to_owned(),
                    self.config.domain.clone(),
                    self.config.hardware_id.unwrap_or_default(),
                    self.config
                        .license_cache
                        .clone()
                        .unwrap_or_else(|| Arc::new(NoopLicenseCache)),
                );
                license_exchange.security = self.security.clone();
                license_exchange.server_public_key = self.server_security.as_ref().and_then(|server_security| {
                    if server_security.server_cert.is_empty() {
                        return None;
                    }
                    match server_public_key_der(&server_security.server_cert) {
                        Ok(public_key) => Some(public_key),
                        Err(error) => {
                            debug!(?error, "unable to extract fallback RDP license public key");
                            None
                        }
                    }
                });

                if self.message_channel_id.is_some() {
                    advance_licensing_exchange(license_exchange, io_channel_id, user_channel_id, input, output)?
                } else {
                    (
                        Written::Nothing,
                        ClientConnectorState::LicensingExchange {
                            io_channel_id,
                            user_channel_id,
                            license_exchange,
                        },
                    )
                }
            }

            //== Licensing ==//
            // Server is sending information regarding licensing.
            // Typically useful when support for more than two simultaneous connections is required (terminal server).
            ClientConnectorState::LicensingExchange {
                io_channel_id,
                user_channel_id,
                license_exchange,
            } => {
                debug!("Licensing Exchange");

                advance_licensing_exchange(license_exchange, io_channel_id, user_channel_id, input, output)?
            }

            //== Optional Multitransport Bootstrapping ==//
            // NOTE: our implementation is not expecting the Auto-Detect Request PDU from server
            ClientConnectorState::MultitransportBootstrapping {
                io_channel_id,
                user_channel_id,
            } => (
                Written::Nothing,
                ClientConnectorState::CapabilitiesExchange {
                    connection_activation: ConnectionActivationSequence::new(
                        self.config.clone(),
                        io_channel_id,
                        user_channel_id,
                    ),
                },
            ),

            //== Capabilities Exchange ==/
            // The server sends the set of capabilities it supports to the client.
            ClientConnectorState::CapabilitiesExchange {
                mut connection_activation,
            } => {
                let written = self.drive_secured_activation(&mut connection_activation, input, output)?;
                match connection_activation.connection_activation_state() {
                    ConnectionActivationState::ConnectionFinalization { .. } => (
                        written,
                        ClientConnectorState::ConnectionFinalization { connection_activation },
                    ),
                    // The inner sequence stays in CapabilitiesExchange when it receives a
                    // Server Deactivate All PDU before the Server Demand Active PDU (sent
                    // by e.g. Windows Server and gnome-remote-desktop); mirror it here and
                    // wait for the next input.
                    ConnectionActivationState::CapabilitiesExchange => (
                        written,
                        ClientConnectorState::CapabilitiesExchange { connection_activation },
                    ),
                    _ => return Err(general_err!("invalid state (this is a bug)")),
                }
            }

            //== Connection Finalization ==//
            // Client and server exchange a few PDUs in order to finalize the connection.
            // Client may send PDUs one after the other without waiting for a response in order to speed up the process.
            ClientConnectorState::ConnectionFinalization {
                mut connection_activation,
            } => {
                let written = self.drive_secured_activation(&mut connection_activation, input, output)?;

                let next_state = if !connection_activation.connection_activation_state().is_terminal() {
                    ClientConnectorState::ConnectionFinalization { connection_activation }
                } else {
                    match connection_activation.connection_activation_state() {
                        ConnectionActivationState::Finalized {
                            desktop_size,
                            share_id,
                            enable_server_pointer,
                            pointer_software_rendering,
                        } => ClientConnectorState::Connected {
                            result: ConnectionResult {
                                io_channel_id: connection_activation.io_channel_id(),
                                user_channel_id: connection_activation.user_channel_id(),
                                message_channel_id: self.message_channel_id,
                                share_id,
                                static_channels: mem::take(&mut self.static_channels),
                                desktop_size,
                                enable_server_pointer,
                                pointer_software_rendering,
                                // The activation factory outlives the connection
                                // sequence and is used for Deactivation-Reactivation.
                                // It never needs the password, so keep a sanitized
                                // copy instead of retaining the secret for the
                                // whole session.
                                activation_factory: ConnectionActivationFactory::new(
                                    password_free_config(&self.config),
                                    connection_activation.io_channel_id(),
                                    connection_activation.user_channel_id(),
                                ),
                                compression_type: self.config.compression_type,
                                security: self.security.take(),
                            },
                        },
                        _ => return Err(general_err!("invalid state (this is a bug)")),
                    }
                };

                (written, next_state)
            }

            //== Connected ==//
            // The client connector job is done.
            ClientConnectorState::Connected { .. } => return Err(general_err!("already connected")),
        };

        self.state = next_state;

        Ok(written)
    }
}

pub fn encode_send_data_request<T: Encode>(
    initiator_id: u16,
    channel_id: u16,
    user_msg: &T,
    buf: &mut WriteBuf,
) -> ConnectorResult<usize> {
    let user_data = encode_vec(user_msg).map_err(ConnectorError::encode)?;

    let pdu = mcs::SendDataRequest {
        initiator_id,
        channel_id,
        user_data: Cow::Owned(user_data),
    };

    let written = ironrdp_core::encode_buf(&X224(pdu), buf).map_err(ConnectorError::encode)?;

    Ok(written)
}


impl ClientConnector {
    /// Wrap raw `user_data` in an MCS Send Data Request / X.224 packet.
    fn encode_raw_send_data_request(
        &self,
        initiator_id: u16,
        channel_id: u16,
        user_data: Vec<u8>,
        buf: &mut WriteBuf,
    ) -> ConnectorResult<usize> {
        let pdu = mcs::SendDataRequest {
            initiator_id,
            channel_id,
            user_data: Cow::Owned(user_data),
        };

        let written = ironrdp_core::encode_buf(&X224(pdu), buf).map_err(ConnectorError::encode)?;

        Ok(written)
    }

    /// Encode a C2S Send Data PDU through the Standard RDP Security envelope
    /// when the cryptor is armed.
    ///
    /// For PDUs that embed their own 4-byte BASIC_SECURITY_HEADER
    /// (autodetect or license PDUs), the embedded header dissolves into the
    /// envelope on the encrypted wire — its type bits travel in `flags` and
    /// the 4 bytes are struck from the body — while the plaintext path keeps
    /// the full PDU shape.
    fn secured_send_data_request_with_header<T: Encode>(
        &self,
        io_channel_id: u16,
        initiator_id: u16,
        channel_id: u16,
        flags: u16,
        msg: &T,
        buf: &mut WriteBuf,
    ) -> ConnectorResult<usize> {
        let encoded = encode_vec(msg).map_err(ConnectorError::encode)?;

        if self.security.is_none() {
            return self.encode_raw_send_data_request(initiator_id, channel_id, encoded, buf);
        }

        let body = encoded
            .get(BASIC_SECURITY_HEADER_SIZE..)
            .ok_or_else(|| general_err!("slow-path PDU too short to carry a BASIC_SECURITY_HEADER"))?;
        let envelope = self
            .apply_security_envelope(io_channel_id, channel_id, flags, false, body)
            .ok_or_else(|| general_err!("standard RDP security cryptor is not armed (this is a bug)"))?;

        self.encode_raw_send_data_request(initiator_id, channel_id, envelope, buf)
    }

    /// Apply the Standard RDP Security envelope (`[flags u16][pad u16]
    /// [MAC 8B][RC4 cipher]`, mac-then-encrypt) to a slow-path PDU body; the
    /// `SEC_ENCRYPT` bit is ORed into `flags` here. `None` when the cryptor
    /// is unarmed.
    ///
    /// The MAC variant follows the channel rules observed on the wire with
    /// Windows servers: I/O-channel uplinks always carry the plain MAC, the
    /// message channel always uses the SECURE_CHECKSUM counter MAC, and the
    /// remaining channels switch to the counter MAC once that variant is
    /// armed (Demand Active extraFlags 0x10). `force_counter` pins the
    /// counter MAC regardless of channel, matching the legacy client's
    /// message-channel sender.
    fn apply_security_envelope(
        &self,
        io_channel_id: u16,
        channel_id: u16,
        mut flags: u16,
        force_counter: bool,
        plaintext: &[u8],
    ) -> Option<Vec<u8>> {
        let security = self.security.as_ref()?;
        let mut sec = security.lock().unwrap();

        let use_counter = if force_counter {
            true
        } else if channel_id == io_channel_id {
            false
        } else if Some(channel_id) == self.message_channel_id {
            true
        } else {
            sec.secure_checksum
        };
        if use_counter {
            flags |= ironrdp_pdu::rdpsec::SEC_SECURE_CHECKSUM;
        }

        Some(sec.encrypt_envelope(flags, plaintext, use_counter))
    }

    /// Decrypt an inbound slow-path PDU when the Standard RDP Security cryptor
    /// is armed (MS-RDPBCGR 5.3). Three inbound shapes exist on the wire:
    ///
    /// - `SEC_ENCRYPT`: RC4 ciphertext behind a MAC; verified and decrypted
    ///   with keystream resynchronisation (`RdpSecurity::decrypt_checked`).
    ///   License and Auto-Detect packets move their embedded security-header
    ///   type bits into the envelope flags; restore the 4-byte header so the
    ///   canonical plaintext decoder sees the full PDU.
    /// - `SEC_LICENSE_PKT` without `SEC_ENCRYPT`: an observed quirk — license
    ///   PDUs travel plaintext with the legacy flag variant (0x8080) in their
    ///   own embedded security header and no envelope at all; the frame passes
    ///   through untouched (`LicensePdu` decoding consumes that header).
    /// - anything else: plaintext, passes through untouched.
    ///
    /// The frame is re-encoded around the recovered payload, preserving the
    /// Send Data Indication wrapper the state machine demuxes on.
    fn decrypt_s2c_input<'a>(&mut self, input: &'a [u8]) -> ConnectorResult<Cow<'a, [u8]>> {
        let Some(security) = self.security.clone() else {
            return Ok(Cow::Borrowed(input));
        };

        let x224 = match decode::<X224<mcs::McsMessage<'_>>>(input) {
            Ok(x224) => x224,
            Err(_) => return Ok(Cow::Borrowed(input)),
        };

        let mcs::McsMessage::SendDataIndication(data) = x224.0 else {
            return Ok(Cow::Borrowed(input));
        };

        let payload = if data.user_data.len() >= 4 {
            let flags = u16::from_le_bytes([data.user_data[0], data.user_data[1]]);
            if flags & SEC_ENCRYPT != 0 {
                if data.user_data.len() < 12 {
                    return Err(general_err!("encrypted slow-path PDU is too short for a MAC"));
                }
                let mac = data.user_data[4..12].to_vec();
                let plain = security.lock().unwrap().decrypt_checked(&data.user_data[12..], &mac);
                if flags & SEC_LICENSE_PKT != 0 {
                    // Encrypted license PDUs carry the LICENSE_PKT type bit in
                    // the envelope flags and start at the licensing preamble;
                    // restore the embedded 4-byte security header so the
                    // LicensePdu decoder sees the canonical plaintext shape.
                    let mut framed = Vec::with_capacity(BASIC_SECURITY_HEADER_SIZE + plain.len());
                    framed.extend_from_slice(&SEC_LICENSE_PKT.to_le_bytes());
                    framed.extend_from_slice(&0u16.to_le_bytes());
                    framed.extend_from_slice(&plain);
                    framed
                } else if flags & BasicSecurityHeaderFlags::AUTODETECT_REQ.bits() != 0 {
                    // Same dissolution for an encrypted connect-time Auto-Detect
                    // Request: the AUTODETECT_REQ type bit is carried by the
                    // envelope, while the decrypted body starts with the
                    // Auto-Detect header. Restore the Basic Security Header so
                    // AutoDetectReqPdu decoding works identically to plaintext.
                    let mut framed = Vec::with_capacity(BASIC_SECURITY_HEADER_SIZE + plain.len());
                    framed.extend_from_slice(&BasicSecurityHeaderFlags::AUTODETECT_REQ.bits().to_le_bytes());
                    framed.extend_from_slice(&0u16.to_le_bytes());
                    framed.extend_from_slice(&plain);
                    framed
                } else {
                    plain
                }
            } else {
                return Ok(Cow::Borrowed(input));
            }
        } else {
            return Ok(Cow::Borrowed(input));
        };

        let pdu = mcs::McsMessage::SendDataIndication(mcs::SendDataIndication {
            initiator_id: data.initiator_id,
            channel_id: data.channel_id,
            user_data: Cow::Owned(payload),
        });
        let frame = encode_vec(&X224(pdu)).map_err(ConnectorError::encode)?;

        Ok(Cow::Owned(frame))
    }

    /// Drive one step of the activation/finalization sub-sequence, securing
    /// the frame it produces when the cryptor is armed.
    ///
    /// The sub-sequences encode Share Control/Data PDUs as complete plaintext
    /// frames (X.224 + MCS Send Data Request), so the frame is decoded back
    /// out, secured, and re-encoded. Activation frames travel on the I/O
    /// channel and therefore always carry the plain MAC.
    fn drive_secured_activation(
        &mut self,
        activation: &mut ConnectionActivationSequence,
        input: &[u8],
        output: &mut WriteBuf,
    ) -> ConnectorResult<Written> {
        if self.security.is_none() {
            return activation.step(input, output);
        }

        let mut scratch = WriteBuf::new();
        let written = activation.step(input, &mut scratch)?;
        if scratch.filled().is_empty() {
            return Ok(written);
        }

        let frame = scratch.into_inner();
        let pdu = decode::<X224<mcs::McsMessage<'_>>>(&frame).map_err(ConnectorError::decode)?;
        let mcs::McsMessage::SendDataRequest(req) = pdu.0 else {
            return Err(general_err!(
                "activation sub-sequence produced a non-SendData frame (this is a bug)"
            ));
        };

        let envelope = self
            .security
            .as_ref()
            .expect("security checked above")
            .lock()
            .unwrap()
            .encrypt_envelope(0, &req.user_data, false);

        let secured = mcs::SendDataRequest {
            initiator_id: req.initiator_id,
            channel_id: req.channel_id,
            user_data: Cow::Owned(envelope),
        };
        let secured_len = ironrdp_core::encode_buf(&X224(secured), output).map_err(ConnectorError::encode)?;

        Written::from_size(secured_len)
    }

    /// Encodes a connect-time Auto-Detect Response on the given MCS channel,
    /// applying the Standard RDP Security envelope when the RC4 cryptor is
    /// armed. Used by the blocking finalize loop for requests (for example a
    /// bandwidth measurement on a non-message channel) that the connector's
    /// own state machine does not answer.
    pub fn encode_autodetect_response(
        &self,
        io_channel_id: u16,
        user_channel_id: u16,
        channel_id: u16,
        response: &rdp::autodetect::AutoDetectRspPdu,
        output: &mut WriteBuf,
    ) -> ConnectorResult<Written> {
        let written = self.secured_send_data_request_with_header(
            io_channel_id,
            user_channel_id,
            channel_id,
            ironrdp_pdu::rdpsec::SEC_AUTODETECT_RSP,
            response,
            output,
        )?;
        Written::from_size(written)
    }

    /// Returns the decoded MCS Send Data Indication when `input` is a PDU on
    /// the negotiated message channel.
    fn message_channel_pdu<'a>(&self, input: &'a [u8]) -> Option<mcs::SendDataIndicationCtx<'a>> {
        let message_channel_id = self.message_channel_id?;
        let ctx = mcs::decode_send_data_indication(input).ok()?;
        (ctx.channel_id == message_channel_id).then_some(ctx)
    }

    /// Handles a PDU that arrived on the message channel while a phase waiting
    /// for its PDU on the I/O channel is current. The phase stays as it is and
    /// keeps waiting for that PDU.
    fn step_message_channel_pdu(
        &mut self,
        ctx: mcs::SendDataIndicationCtx<'_>,
        user_channel_id: u16,
        output: &mut WriteBuf,
    ) -> ConnectorResult<Written> {
        let io_channel_id = match &self.state {
            ClientConnectorState::ConnectTimeAutoDetection { io_channel_id, .. }
            | ClientConnectorState::LicensingExchange { io_channel_id, .. } => *io_channel_id,
            ClientConnectorState::CapabilitiesExchange { connection_activation }
            | ClientConnectorState::ConnectionFinalization { connection_activation } => {
                connection_activation.io_channel_id()
            }
            _ => return Ok(Written::Nothing),
        };

        if let Some(request) = auto_detect_request(ctx.user_data) {
            debug!(
                ?request,
                phase = self.state.name(),
                "Answering a connect-time Auto-Detect Request on the message channel"
            );
            self.respond_to_connect_time_autodetect(
                request,
                io_channel_id,
                ctx.channel_id,
                user_channel_id,
                output,
            )
        } else {
            debug!(
                phase = self.state.name(),
                channel_id = ctx.channel_id,
                len = ctx.user_data.len(),
                "Ignoring a non-Auto-Detect PDU on the message channel"
            );
            Ok(Written::Nothing)
        }
    }

    /// Reply to a connect-time Auto-Detect Request, securing the response when
    /// the Standard RDP Security cryptor is armed.
    ///
    /// RTT requests are answered immediately. Bandwidth Start opens a
    /// measurement window, Payload PDUs add to its byte count, and the
    /// connect-time Stop must be answered with Bandwidth Measure Results:
    /// FreeRDP-based servers (GNOME Remote Desktop) wait for that reply before
    /// proceeding to licensing ([MS-RDPBCGR] 2.2.14.1.4, 3.2.5.14).
    fn respond_to_connect_time_autodetect(
        &mut self,
        request: rdp::autodetect::AutoDetectRequest,
        io_channel_id: u16,
        message_channel_id: u16,
        user_channel_id: u16,
        output: &mut WriteBuf,
    ) -> ConnectorResult<Written> {
        use ironrdp_pdu::rdp::autodetect::{
            AutoDetectRequest, AutoDetectResponse, AutoDetectRspPdu, BW_RESULTS_CONNECT_TIME,
            BW_START_CONNECT_TIME, BW_STOP_CONNECT_TIME,
        };

        match request {
            AutoDetectRequest::RttRequest { sequence_number, .. } => {
                let response = AutoDetectRspPdu::new(AutoDetectResponse::RttResponse { sequence_number });
                let written = self.secured_send_data_request_with_header(
                    io_channel_id,
                    user_channel_id,
                    message_channel_id,
                    ironrdp_pdu::rdpsec::SEC_AUTODETECT_RSP,
                    &response,
                    output,
                )?;
                Written::from_size(written)
            }
            // Start opens the measurement window ([MS-RDPBCGR] 2.2.14.1.2);
            // no reply is due. Only the connect-time variant belongs to this
            // exchange.
            AutoDetectRequest::BandwidthMeasureStart {
                request_type: BW_START_CONNECT_TIME,
                ..
            } => {
                self.connect_time_bw_started_at = Some(Instant::now());
                self.connect_time_bw_bytes = 0;
                Ok(Written::Nothing)
            }
            AutoDetectRequest::BandwidthMeasureStart { request_type, .. } => {
                debug!(
                    request_type,
                    "Ignoring a non-connect-time Bandwidth Measure Start"
                );
                Ok(Written::Nothing)
            }
            // Payload PDUs are counted only while a connect-time window is
            // open. Their 8-byte Auto-Detect header is part of the measurement.
            AutoDetectRequest::BandwidthMeasurePayload { payload, .. } => {
                if self.connect_time_bw_started_at.is_some() {
                    self.connect_time_bw_bytes = self
                        .connect_time_bw_bytes
                        .saturating_add(counted_len(payload.len()));
                } else {
                    debug!("Ignoring a Bandwidth Measure Payload without a connect-time Start");
                }
                Ok(Written::Nothing)
            }
            // Stop closes the window and is answered with the measured time and
            // bytes ([MS-RDPBCGR] 2.2.14.1.4). Closing without an open window is
            // answered with the minimum interval, mirroring FreeRDP.
            AutoDetectRequest::BandwidthMeasureStop {
                sequence_number,
                request_type: BW_STOP_CONNECT_TIME,
                payload,
            } => {
                let stop_bytes = payload.as_ref().map_or(0, |p| counted_len(p.len()));
                let (time_delta_ms, byte_count) = match self.connect_time_bw_started_at.take() {
                    Some(started_at) => {
                        let measured_ms =
                            u32::try_from(started_at.elapsed().as_millis()).unwrap_or(u32::MAX);
                        (
                            measured_ms.max(UNMEASURABLE_INTERVAL_MS),
                            self.connect_time_bw_bytes.saturating_add(stop_bytes),
                        )
                    }
                    None => (UNMEASURABLE_INTERVAL_MS, stop_bytes),
                };
                self.connect_time_bw_bytes = 0;

                let response = AutoDetectRspPdu::new(AutoDetectResponse::BandwidthMeasureResults {
                    sequence_number,
                    response_type: BW_RESULTS_CONNECT_TIME,
                    time_delta_ms,
                    byte_count,
                });
                let written = self.secured_send_data_request_with_header(
                    io_channel_id,
                    user_channel_id,
                    message_channel_id,
                    ironrdp_pdu::rdpsec::SEC_AUTODETECT_RSP,
                    &response,
                    output,
                )?;
                Written::from_size(written)
            }
            AutoDetectRequest::BandwidthMeasureStop { request_type, .. } => {
                warn!(
                    request_type,
                    "Ignoring a non-connect-time Bandwidth Measure Stop"
                );
                Ok(Written::Nothing)
            }
            // Network Characteristics Result is informational and has no
            // connect-time reply.
            _ => Ok(Written::Nothing),
        }
    }
}

/// Whether `user_data` starts with a Basic Security Header carrying `flag`.
fn security_header_contains(user_data: &[u8], flag: BasicSecurityHeaderFlags) -> bool {
    decode::<rdp::headers::BasicSecurityHeader>(user_data)
        .map(|header| header.flags.contains(flag))
        .unwrap_or(false)
}

/// Decodes a connect-time Auto-Detect Request from `user_data` only when it
/// carries the `AUTODETECT_REQ` Basic Security Header, so other message-channel
/// PDUs are not mistaken for requests.
fn auto_detect_request(user_data: &[u8]) -> Option<rdp::autodetect::AutoDetectRequest> {
    if !security_header_contains(user_data, BasicSecurityHeaderFlags::AUTODETECT_REQ) {
        return None;
    }
    match decode::<rdp::autodetect::AutoDetectReqPdu>(user_data) {
        Ok(pdu) => Some(pdu.request),
        Err(error) => {
            warn!(?error, "Invalid connect-time Auto-Detect Request on the message channel");
            None
        }
    }
}

/// A copy of the connector configuration with the password (or smart-card PIN)
/// removed. Used for sequences that outlive authentication.
fn password_free_config(config: &Config) -> Config {
    let mut sanitized = config.clone();
    sanitized.credentials = match &config.credentials {
        crate::Credentials::UsernamePassword { username, .. } => crate::Credentials::UsernamePassword {
            username: username.clone(),
            password: String::new(),
        },
        crate::Credentials::SmartCard { .. } => crate::Credentials::UsernamePassword {
            username: String::new(),
            password: String::new(),
        },
    };
    sanitized.autologon = false;
    sanitized
}

fn create_gcc_blocks<'a>(
    config: &Config,
    selected_protocol: nego::SecurityProtocol,
    static_channels: impl Iterator<Item = &'a StaticVirtualChannel>,
    cluster_data: Option<&gcc::ClientClusterData>,
) -> ConnectorResult<gcc::ClientGccBlocks> {
    use ironrdp_pdu::gcc::{
        ClientCoreData, ClientCoreOptionalData, ClientEarlyCapabilityFlags, ClientGccBlocks, ClientNetworkData,
        ClientSecurityData, ColorDepth, ConnectionType, EncryptionMethod, HighColorDepth, MonitorOrientation,
        RdpVersion, SecureAccessSequence, SupportedColorDepths,
    };

    let max_color_depth = config.bitmap.as_ref().map(|bitmap| bitmap.color_depth).unwrap_or(32);

    // Derive the preferred depth indicator. 32bpp has no highColorDepth value; it is
    // expressed via WANT_32_BPP_SESSION in earlyCapabilityFlags instead.
    let high_color_depth = match max_color_depth {
        15 => HighColorDepth::Rgb555Bpp16,
        16 => HighColorDepth::Rgb565Bpp16,
        24 | 32 => HighColorDepth::Bpp24,
        _ => {
            return Err(reason_err!(
                "create gcc blocks",
                "unsupported color depth: {max_color_depth}"
            ));
        }
    };

    // Advertise all colour depth capabilities unconditionally. The preferred depth is
    // expressed via highColorDepth and WANT_32_BPP_SESSION, not by restricting this
    // bitmask. This lets servers negotiate down without resetting the connection.
    let supported_color_depths = SupportedColorDepths::BPP32
        | SupportedColorDepths::BPP24
        | SupportedColorDepths::BPP16
        | SupportedColorDepths::BPP15;

    let channels = static_channels
        .map(ironrdp_svc::make_channel_definition)
        .collect::<Vec<_>>();

    Ok(ClientGccBlocks {
        core: ClientCoreData {
            version: RdpVersion::V5_PLUS,
            desktop_width: config.desktop_size.width,
            desktop_height: config.desktop_size.height,
            color_depth: ColorDepth::Bpp8, // ignored because we use the optional core data below
            sec_access_sequence: SecureAccessSequence::Del,
            keyboard_layout: config.keyboard_layout,
            client_build: config.client_build,
            client_name: config.client_name.clone(),
            keyboard_type: config.keyboard_type,
            keyboard_subtype: config.keyboard_subtype,
            keyboard_functional_keys_count: config.keyboard_functional_keys_count,
            ime_file_name: config.ime_file_name.clone(),
            optional_data: ClientCoreOptionalData {
                post_beta2_color_depth: Some(ColorDepth::Bpp8), // ignored because we set high_color_depth
                client_product_id: Some(1),
                serial_number: Some(0),
                high_color_depth: Some(high_color_depth),
                supported_color_depths: Some(supported_color_depths),
                early_capability_flags: {
                    let mut early_capability_flags = ClientEarlyCapabilityFlags::VALID_CONNECTION_TYPE
                        | ClientEarlyCapabilityFlags::SUPPORT_ERR_INFO_PDU
                        | ClientEarlyCapabilityFlags::STRONG_ASYMMETRIC_KEYS
                        | ClientEarlyCapabilityFlags::SUPPORT_NET_CHAR_AUTODETECT
                        | ClientEarlyCapabilityFlags::SUPPORT_SKIP_CHANNELJOIN
                        // Remotix всегда подключает DrdynvcClient с EGFX-слушателем
                        // (MS-RDPEGFX), поэтому сообщаем серверу о поддержке
                        // графического динамического канала. Без этого флага
                        // Windows-серверы шлют только медленные bitmap-обновления.
                        | ClientEarlyCapabilityFlags::SUPPORT_DYN_VC_GFX_PROTOCOL;

                    // TODO(#136): support for ClientEarlyCapabilityFlags::SUPPORT_STATUS_INFO_PDU

                    if max_color_depth == 32 {
                        early_capability_flags |= ClientEarlyCapabilityFlags::WANT_32_BPP_SESSION;
                    }

                    Some(early_capability_flags)
                },
                dig_product_id: Some(config.dig_product_id.clone()),
                connection_type: Some(ConnectionType::Lan),
                server_selected_protocol: Some(selected_protocol),
                desktop_physical_width: Some(0),  // 0 per FreeRDP
                desktop_physical_height: Some(0), // 0 per FreeRDP
                desktop_orientation: if config.desktop_size.width > config.desktop_size.height {
                    Some(MonitorOrientation::Landscape.as_u16())
                } else {
                    Some(MonitorOrientation::Portrait.as_u16())
                },
                desktop_scale_factor: Some(config.desktop_scale_factor),
                device_scale_factor: if config.desktop_scale_factor >= 100 && config.desktop_scale_factor <= 500 {
                    Some(100)
                } else {
                    Some(0)
                },
            },
        },
        security: ClientSecurityData {
            // A Windows server picks 40-bit RC4 unless BIT_40 is offered
            // alongside BIT_128; empty (CRYPTO_NONE) without the standard path.
            encryption_methods: if selected_protocol.is_standard_rdp_security() {
                EncryptionMethod::BIT_40 | EncryptionMethod::BIT_128 | EncryptionMethod::BIT_56
            } else {
                EncryptionMethod::empty()
            },
            ext_encryption_methods: 0,
        },
        network: if channels.is_empty() {
            None
        } else {
            Some(ClientNetworkData { channels })
        },
        cluster: cluster_data.cloned(),
        monitor: None,
        // Request the MCS message channel, which carries network auto-detect
        // ([MS-RDPBCGR] 2.2.14) and the multitransport / heartbeat PDUs. The
        // server assigns its ID in Server Message Channel Data.
        message_channel: Some(gcc::ClientMessageChannelData),
        multi_transport_channel: config
            .multitransport_flags
            .map(|flags| gcc::MultiTransportChannelData { flags }),
        monitor_extended: None,
    })
}

fn create_client_info_pdu(config: &Config, client_addr: &SocketAddr) -> rdp::ClientInfoPdu {
    use ironrdp_pdu::rdp::ClientInfoPdu;
    use ironrdp_pdu::rdp::client_info::{
        AddressFamily, ClientInfo, ClientInfoFlags, CompressionType, Credentials, ExtendedClientInfo,
        ExtendedClientOptionalInfo,
    };
    use ironrdp_pdu::rdp::headers::BasicSecurityHeader;

    let security_header = BasicSecurityHeader {
        flags: BasicSecurityHeaderFlags::INFO_PKT,
    };

    // Default flags for all sessions
    let mut flags = ClientInfoFlags::MOUSE
        | ClientInfoFlags::MOUSE_HAS_WHEEL
        | ClientInfoFlags::UNICODE
        | ClientInfoFlags::DISABLE_CTRL_ALT_DEL
        | ClientInfoFlags::LOGON_NOTIFY
        | ClientInfoFlags::LOGON_ERRORS
        | ClientInfoFlags::VIDEO_DISABLE
        | ClientInfoFlags::ENABLE_WINDOWS_KEY
        | ClientInfoFlags::MAXIMIZE_SHELL;

    if config.autologon {
        flags |= ClientInfoFlags::AUTOLOGON;
    }

    if let crate::Credentials::SmartCard { .. } = &config.credentials {
        flags |= ClientInfoFlags::PASSWORD_IS_SC_PIN;
    }

    if !config.enable_audio_playback {
        flags |= ClientInfoFlags::NO_AUDIO_PLAYBACK;
    }

    // Advertise bulk compression support if configured
    let compression_type = if let Some(ct) = config.compression_type {
        flags |= ClientInfoFlags::COMPRESSION;
        info!(compression_type = ?ct, "Advertising bulk compression in Client Info PDU");
        ct
    } else {
        CompressionType::K8 // ignored if ClientInfoFlags::COMPRESSION is not set
    };

    let client_info = ClientInfo {
        credentials: Credentials {
            username: config.credentials.username().unwrap_or("").to_owned(),
            password: config.credentials.secret().to_owned(),
            domain: config.domain.clone(),
        },
        code_page: 0, // ignored if the keyboardLayout field of the Client Core Data is set to zero
        flags,
        compression_type,
        alternate_shell: config.alternate_shell.clone(),
        work_dir: config.work_dir.clone(),
        extra_info: ExtendedClientInfo {
            address_family: match client_addr {
                SocketAddr::V4(_) => AddressFamily::INET,
                SocketAddr::V6(_) => AddressFamily::INET_6,
            },
            address: client_addr.ip().to_string(),
            dir: config.client_dir.clone(),
            optional_data: ExtendedClientOptionalInfo::builder()
                .timezone(config.timezone_info.clone())
                .session_id(0)
                .performance_flags(config.performance_flags)
                .build(),
        },
    };

    ClientInfoPdu {
        security_header,
        client_info,
    }
}

