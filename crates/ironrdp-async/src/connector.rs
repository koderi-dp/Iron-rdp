use core::pin::Pin;
use core::task::Poll;

use ironrdp_connector::credssp::{CredsspAuth, CredsspProcessGenerator, CredsspSequence, KerberosConfig};
use ironrdp_connector::sspi::credssp::ClientState;
use ironrdp_connector::sspi::generator::GeneratorState;
use ironrdp_connector::{
    ClientConnector, ConnectionOutcome, ConnectorError, ConnectorResult, DeferredMultitransport, ServerName,
    State as _, general_err,
};
use ironrdp_core::WriteBuf;
use tracing::{debug, info, instrument, trace, warn};

use crate::framed::{Framed, FramedRead, FramedWrite, single_sequence_step_write};
use crate::{NetworkClient, single_sequence_step, single_sequence_step_read};

#[non_exhaustive]
pub struct ShouldUpgrade;

#[instrument(skip_all)]
pub async fn connect_begin<S>(framed: &mut Framed<S>, connector: &mut ClientConnector) -> ConnectorResult<ShouldUpgrade>
where
    S: FramedRead + FramedWrite,
{
    let mut buf = WriteBuf::new();

    info!("Begin connection procedure");

    while !connector.should_perform_security_upgrade() {
        single_sequence_step(framed, connector, &mut buf).await?;
    }

    Ok(ShouldUpgrade)
}

/// # Panics
///
/// Panics if connector state is not [ClientConnectorState::EnhancedSecurityUpgrade].
pub fn skip_connect_begin(connector: &mut ClientConnector) -> ShouldUpgrade {
    assert!(connector.should_perform_security_upgrade());
    ShouldUpgrade
}

#[non_exhaustive]
pub struct Upgraded;

#[instrument(skip_all)]
pub fn mark_as_upgraded(_: ShouldUpgrade, connector: &mut ClientConnector) -> Upgraded {
    trace!("Marked as upgraded");
    connector.mark_security_upgrade_as_done();
    Upgraded
}

#[instrument(skip_all)]
pub async fn connect_finalize<S, N>(
    upgraded: Upgraded,
    connector: ClientConnector,
    framed: &mut Framed<S>,
    network_client: &mut N,
    server_name: ServerName,
    server_public_key: Vec<u8>,
    kerberos_config: Option<KerberosConfig>,
) -> ConnectorResult<ConnectionOutcome>
where
    S: FramedRead + FramedWrite,
    N: NetworkClient,
{
    Box::pin(connect_finalize_with_multitransport(
        upgraded,
        connector,
        framed,
        network_client,
        server_name,
        server_public_key,
        kerberos_config,
        |_, _| async {
            Ok(ironrdp_connector::MultitransportResult::Failure(
                ironrdp_pdu::rdp::multitransport::MultitransportResponsePdu::E_ABORT,
            ))
        },
    ))
    .await
}

/// Completes the connection sequence with application-owned multitransport setup.
///
/// The handler receives one Initiate Multitransport Request at a time and returns the result to send over the main RDP connection.
///
/// Returning `MultitransportResult::Failure` reports setup failure and continues connection finalization over TCP.
/// Returning an error aborts connection finalization after attempting to report `E_ABORT` to the server.
/// Store each successfully established transport in application state that outlives this call.
#[expect(
    clippy::too_many_arguments,
    reason = "extends the established connection-finalization API with a multitransport callback"
)]
#[instrument(skip_all)]
pub async fn connect_finalize_with_multitransport<S, N, H>(
    _: Upgraded,
    mut connector: ClientConnector,
    framed: &mut Framed<S>,
    network_client: &mut N,
    server_name: ServerName,
    server_public_key: Vec<u8>,
    kerberos_config: Option<KerberosConfig>,
    mut multitransport_handler: H,
) -> ConnectorResult<ConnectionOutcome>
where
    S: FramedRead + FramedWrite,
    N: NetworkClient,
    H: AsyncFnMut(
        ironrdp_pdu::rdp::multitransport::MultitransportRequestPdu,
        bool,
    ) -> ConnectorResult<ironrdp_connector::MultitransportResult>,
{
    let mut buf = WriteBuf::new();

    if connector.should_perform_credssp() {
        perform_credssp_step(
            &mut connector,
            framed,
            network_client,
            &mut buf,
            server_name,
            server_public_key,
            kerberos_config,
        )
        .await?;
    }

    let outcome = loop {
        if connector.should_perform_multitransport() {
            let request = connector
                .multitransport_request()
                .cloned()
                .ok_or_else(|| general_err!("multitransport is pending without a request"))?;
            let soft_sync = connector
                .multitransport_soft_sync_negotiated()
                .ok_or_else(|| general_err!("multitransport is pending without Soft-Sync state"))?;
            let result = match multitransport_handler(request, soft_sync).await {
                Ok(result) => result,
                Err(error) => {
                    if let Err(response_error) = complete_multitransport(
                        &mut connector,
                        framed,
                        ironrdp_connector::MultitransportResult::Failure(
                            ironrdp_pdu::rdp::multitransport::MultitransportResponsePdu::E_ABORT,
                        ),
                    )
                    .await
                    {
                        warn!(%response_error, "Failed to send multitransport abort response");
                    }

                    return Err(error);
                }
            };
            complete_multitransport(&mut connector, framed, result).await?;
            continue;
        }

        single_sequence_step(framed, &mut connector, &mut buf).await?;

        if let Some(outcome) = connector.state.take_outcome() {
            break outcome;
        }
    };

    match &outcome {
        ConnectionOutcome::Connected(_) => info!("Connected with success"),
        ConnectionOutcome::Redirected(redirection) => {
            info!(session_id = redirection.session_id, "Server redirected the connection");
        }
    }

    Ok(outcome)
}

/// What a concurrent multitransport handler decides for one Initiate Multitransport Request.
///
/// See [`connect_finalize_with_concurrent_multitransport`].
pub enum MultitransportStart<F> {
    /// Report this outcome now, before the connection sequence goes on; for a request the application declines.
    Respond(ironrdp_connector::MultitransportResult),
    /// Establish the transport with this future while the connection sequence, and the session after it, go on.
    ///
    /// It resolves to the outcome to report and whatever the application wants back with it, such as the transport.
    Concurrent(F),
}

/// A multitransport attempt still running when the connection sequence ended.
///
/// Drive `attempt` alongside the session. When it resolves, report its outcome on the main connection with
/// [`DeferredMultitransport::encode_response`] (or [`report_multitransport`]), from whatever owns the connection's
/// writer then. Dropping it cancels the attempt; the response is then never sent, which leaves the server to time
/// the sideband channel out, as when the connection ends.
pub struct PendingMultitransport<F> {
    /// What reporting the outcome takes.
    pub deferred: DeferredMultitransport,
    /// The attempt itself.
    pub attempt: Pin<Box<F>>,
}

/// A multitransport attempt that ended during the connection sequence, and whose outcome has been reported.
pub struct FinishedMultitransport<T> {
    /// The request the attempt answered.
    pub deferred: DeferredMultitransport,
    /// The reported outcome.
    pub result: ironrdp_connector::MultitransportResult,
    /// What the attempt produced besides its outcome.
    pub output: T,
}

/// The multitransport attempts [`connect_finalize_with_concurrent_multitransport`] started.
pub struct ConcurrentMultitransport<F, T> {
    /// Attempts that ended during the connection sequence. Their outcomes have been reported.
    pub finished: Vec<FinishedMultitransport<T>>,
    /// Attempts still running.
    pub pending: Vec<PendingMultitransport<F>>,
}

/// Completes the connection sequence while multitransport attempts run alongside it.
///
/// Unlike [`connect_finalize_with_multitransport`], which waits for each attempt before reading the server's next
/// PDU, this lets the connection sequence go on while the sideband transport is being established, as mstsc and
/// FreeRDP do. A server whose UDP datagrams go unanswered then delays nothing: the session starts on the main
/// connection and the attempt's failure is reported whenever it gives up.
///
/// The protocol allows this. [MS-RDPBCGR] 1.3.1.1 creates the sideband channel "out-of-band", and 3.2.5.15.1 asks for
/// the Initiate Multitransport Response when the attempt has failed, or under Soft-Sync when it has ended either way,
/// without placing it in the connection sequence. Under Soft-Sync ([MS-RDPEDYC] 3.1.5.3) dynamic channels start on
/// the main connection anyway and move to the tunnel only after a successful response, whenever that comes.
///
/// `multitransport_handler` is called for each request as it arrives. An attempt that ends before the connection
/// sequence does has its outcome reported at once, while the connection may be waiting for the server's next PDU (a
/// server may wait for the response). Attempts still running at the end are returned for the caller to drive; see
/// [`PendingMultitransport`]. An error ends the connection sequence and drops every running attempt.
///
/// [MS-RDPBCGR]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpbcgr/023f1e69-cfe8-4ee6-9ee0-7e759fb4e4ee
/// [MS-RDPEDYC]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpedyc/61849668-de21-4668-8478-3f3c10c6c992
#[expect(
    clippy::too_many_arguments,
    reason = "mirrors connect_finalize_with_multitransport, whose arguments it shares"
)]
#[instrument(skip_all)]
pub async fn connect_finalize_with_concurrent_multitransport<S, N, H, F, T>(
    _: Upgraded,
    mut connector: ClientConnector,
    framed: &mut Framed<S>,
    network_client: &mut N,
    server_name: ServerName,
    server_public_key: Vec<u8>,
    kerberos_config: Option<KerberosConfig>,
    mut multitransport_handler: H,
) -> ConnectorResult<(ConnectionOutcome, ConcurrentMultitransport<F, T>)>
where
    S: FramedRead + FramedWrite,
    N: NetworkClient,
    H: FnMut(ironrdp_pdu::rdp::multitransport::MultitransportRequestPdu, bool) -> MultitransportStart<F>,
    F: Future<Output = (ironrdp_connector::MultitransportResult, T)>,
{
    let mut buf = WriteBuf::new();
    let mut attempts = ConcurrentMultitransport {
        finished: Vec::new(),
        pending: Vec::new(),
    };

    if connector.should_perform_credssp() {
        perform_credssp_step(
            &mut connector,
            framed,
            network_client,
            &mut buf,
            server_name,
            server_public_key,
            kerberos_config,
        )
        .await?;
    }

    let outcome = loop {
        if connector.should_perform_multitransport() {
            let request = connector
                .multitransport_request()
                .cloned()
                .ok_or_else(|| general_err!("multitransport is pending without a request"))?;
            let soft_sync = connector
                .multitransport_soft_sync_negotiated()
                .ok_or_else(|| general_err!("multitransport is pending without Soft-Sync state"))?;
            match multitransport_handler(request, soft_sync) {
                MultitransportStart::Respond(result) => complete_multitransport(&mut connector, framed, result).await?,
                MultitransportStart::Concurrent(attempt) => {
                    let deferred = connector.defer_multitransport()?;
                    debug!(
                        request_id = deferred.request().request_id,
                        "Establishing the multitransport channel alongside the connection sequence"
                    );
                    attempts.pending.push(PendingMultitransport {
                        deferred,
                        attempt: Box::pin(attempt),
                    });
                }
            }
            continue;
        }

        buf.clear();
        // Reading the next PDU is cancel safe, so an attempt that ends first simply wins and the read starts over.
        let step = {
            let read = core::pin::pin!(single_sequence_step_read(framed, &mut connector, &mut buf));
            race(read, first_finished(&mut attempts.pending)).await
        };
        match step {
            Either::Left(written) => {
                single_sequence_step_write(framed, &mut buf, written?).await?;
                if let Some(outcome) = connector.state.take_outcome() {
                    break outcome;
                }
            }
            Either::Right((index, (result, output))) => {
                let PendingMultitransport { deferred, .. } = attempts.pending.swap_remove(index);
                debug!(
                    request_id = deferred.request().request_id,
                    ?result,
                    "Multitransport attempt ended during the connection sequence"
                );
                report_multitransport(framed, &deferred, &result).await?;
                attempts.finished.push(FinishedMultitransport {
                    deferred,
                    result,
                    output,
                });
            }
        }
    };

    match &outcome {
        ConnectionOutcome::Connected(_) => info!("Connected with success"),
        ConnectionOutcome::Redirected(redirection) => {
            info!(session_id = redirection.session_id, "Server redirected the connection");
        }
    }

    Ok((outcome, attempts))
}

/// Reports the outcome of a multitransport attempt deferred with [`ClientConnector::defer_multitransport`] on the
/// main connection, when one is owed.
pub async fn report_multitransport<S>(
    framed: &mut Framed<S>,
    deferred: &DeferredMultitransport,
    result: &ironrdp_connector::MultitransportResult,
) -> ConnectorResult<()>
where
    S: FramedWrite,
{
    let mut buf = WriteBuf::new();
    let written = deferred.encode_response(result, &mut buf)?;
    if written.size().is_some() {
        framed
            .write_all(buf.filled())
            .await
            .map_err(|e| ironrdp_connector::custom_err!("write multitransport response", e))?;
    }
    Ok(())
}

enum Either<L, R> {
    Left(L),
    Right(R),
}

/// Resolves with whichever of `left` and `right` is ready first, `left` when both are.
async fn race<L, R>(mut left: Pin<&mut L>, right: R) -> Either<L::Output, R::Output>
where
    L: Future,
    R: Future,
{
    let mut right = core::pin::pin!(right);
    core::future::poll_fn(|cx| {
        if let Poll::Ready(output) = left.as_mut().poll(cx) {
            return Poll::Ready(Either::Left(output));
        }
        right.as_mut().poll(cx).map(Either::Right)
    })
    .await
}

/// Resolves with the index and output of the first attempt to end; never, when there are none.
async fn first_finished<F: Future>(attempts: &mut [PendingMultitransport<F>]) -> (usize, F::Output) {
    core::future::poll_fn(|cx| {
        attempts
            .iter_mut()
            .enumerate()
            .find_map(|(index, pending)| match pending.attempt.as_mut().poll(cx) {
                Poll::Ready(output) => Some((index, output)),
                Poll::Pending => None,
            })
            .map_or(Poll::Pending, Poll::Ready)
    })
    .await
}

/// Sends the response for the connector's pending multitransport request.
#[instrument(skip_all)]
pub async fn complete_multitransport<S>(
    connector: &mut ClientConnector,
    framed: &mut Framed<S>,
    result: ironrdp_connector::MultitransportResult,
) -> ConnectorResult<()>
where
    S: FramedRead + FramedWrite,
{
    let mut buf = WriteBuf::new();
    let written = connector.complete_multitransport(result, &mut buf)?;
    if written.size().is_some() {
        framed
            .write_all(buf.filled())
            .await
            .map_err(|e| ironrdp_connector::custom_err!("write multitransport response", e))?;
    }
    Ok(())
}

async fn resolve_generator(
    generator: &mut CredsspProcessGenerator<'_>,
    network_client: &mut impl NetworkClient,
) -> ConnectorResult<ClientState> {
    let mut state = generator.start();

    loop {
        match state {
            GeneratorState::Suspended(request) => {
                let response = network_client.send(&request).await?;
                state = generator.resume(Ok(response));
            }
            GeneratorState::Completed(client_state) => {
                break client_state
                    .map_err(|e| ConnectorError::new("CredSSP", ironrdp_connector::ConnectorErrorKind::Credssp(e)));
            }
        }
    }
}

/// Run the CredSSP/NLA exchange on an already-TLS stream.
///
/// Does not touch [`ClientConnector`] state; callers that drive a connector should call
/// [`ClientConnector::mark_credssp_as_done`] afterwards when appropriate.
#[instrument(level = "trace", skip_all)]
pub async fn perform_credssp<S, N>(
    framed: &mut Framed<S>,
    network_client: &mut N,
    buf: &mut WriteBuf,
    sequence: CredsspSequence,
    ts_request: ironrdp_connector::sspi::credssp::TsRequest,
) -> ConnectorResult<()>
where
    S: FramedRead + FramedWrite,
    N: NetworkClient,
{
    if sequence.remote_guard_enabled() {
        return Err(general_err!(
            "RCG requires perform_credssp_with_context and complete_credssp"
        ));
    }
    perform_credssp_with_context(framed, network_client, buf, sequence, ts_request).await?;
    Ok(())
}

/// Runs NLA without discarding the authenticated context.
///
/// Pass the returned sequence to [`ClientConnector::complete_credssp`] before continuing RDP.
#[instrument(level = "trace", skip_all)]
pub async fn perform_credssp_with_context<S, N>(
    framed: &mut Framed<S>,
    network_client: &mut N,
    buf: &mut WriteBuf,
    mut sequence: CredsspSequence,
    mut ts_request: ironrdp_connector::sspi::credssp::TsRequest,
) -> ConnectorResult<CredsspSequence>
where
    S: FramedRead + FramedWrite,
    N: NetworkClient,
{
    loop {
        let client_state = {
            let mut generator = sequence.process_ts_request(ts_request);
            trace!("resolving network");
            resolve_generator(&mut generator, network_client).await?
        }; // drop generator

        buf.clear();
        let written = sequence.handle_process_result(client_state, buf)?;

        if let Some(response_len) = written.size() {
            let response = &buf[..response_len];
            trace!(response_len, "Send response");
            framed
                .write_all(response)
                .await
                .map_err(|e| ironrdp_connector::custom_err!("write all", e))?;
        }

        let Some(next_pdu_hint) = sequence.next_pdu_hint() else {
            break;
        };

        debug!(hint = ?next_pdu_hint, "Wait for PDU");

        let pdu = framed
            .read_by_hint(next_pdu_hint)
            .await
            .map_err(|e| ironrdp_connector::custom_err!("read frame by hint", e))?;

        trace!(length = pdu.len(), "PDU received");

        if let Some(next_request) = sequence.decode_server_message(&pdu)? {
            ts_request = next_request;
        } else {
            break;
        }
    }

    Ok(sequence)
}

#[instrument(level = "trace", skip_all)]
async fn perform_credssp_step<S, N>(
    connector: &mut ClientConnector,
    framed: &mut Framed<S>,
    network_client: &mut N,
    buf: &mut WriteBuf,
    server_name: ServerName,
    server_public_key: Vec<u8>,
    kerberos_config: Option<KerberosConfig>,
) -> ConnectorResult<()>
where
    S: FramedRead + FramedWrite,
    N: NetworkClient,
{
    assert!(connector.should_perform_credssp());

    debug!(connector.state = connector.state.name(), "Begin CredSSP");

    let (sequence, ts_request) = CredsspSequence::init_for_connector(
        connector,
        server_name,
        server_public_key,
        kerberos_config.map_or(CredsspAuth::Ntlm, |config| CredsspAuth::Negotiate(Some(config))),
    )?;

    let sequence = perform_credssp_with_context(framed, network_client, buf, sequence, ts_request).await?;
    connector.complete_credssp(sequence)?;

    Ok(())
}
