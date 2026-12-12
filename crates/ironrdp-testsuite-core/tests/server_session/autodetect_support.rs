//! Auto-detect requests go only to a client that said it supports them ([MS-RDPBCGR] 2.2.1.3.2).
//!
//! [MS-RDPBCGR]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpbcgr/

use ironrdp_pdu::gcc::ClientEarlyCapabilityFlags;
use ironrdp_server_session::ServerActiveStageOutput;
use ironrdp_svc::SvcMessage;

use super::{builder, graphics_channels, now};

/// Large enough that a client supporting auto-detect would get it bracketed with a bandwidth measurement.
const LARGE_WRITE: usize = 10 * 1024;

// oracle: spec MS-RDPBCGR §2.2.1.3.2, RNS_UD_CS_SUPPORT_NETCHAR_AUTODETECT "indicates that the client supports network
// characteristics detection using the structures and PDUs described in section 2.2.14".
// oracle: mutant sending auto-detect requests on the message channel whatever the client's early capability flags.
#[test]
fn a_client_without_network_autodetect_gets_no_probes_and_no_bandwidth_measurement() {
    let mut builder = builder(graphics_channels());
    builder.autodetect = true;
    builder.client_early_capability_flags = ClientEarlyCapabilityFlags::SUPPORT_ERR_INFO_PDU;
    let mut stage = builder.build();

    assert!(
        stage.drive_autodetect(now()).expect("drive auto-detect").is_empty(),
        "no RTT request for a client that does not support auto-detect"
    );
    let outputs = stage
        .encode_egfx_messages(None, vec![SvcMessage::from(vec![1; LARGE_WRITE])], now())
        .expect("encode the batch");
    assert!(
        matches!(outputs.as_slice(), [ServerActiveStageOutput::ResponseFrame(_)]),
        "the graphics alone, no bandwidth Start and Stop: {outputs:?}"
    );
}

#[test]
fn a_client_with_network_autodetect_gets_a_probe() {
    let mut builder = builder(graphics_channels());
    builder.autodetect = true;
    builder.client_early_capability_flags = ClientEarlyCapabilityFlags::SUPPORT_NET_CHAR_AUTODETECT;
    let mut stage = builder.build();

    assert_eq!(stage.drive_autodetect(now()).expect("drive auto-detect").len(), 1);
}
