//! The Flight service of a coordinator or a worker ([`Service`]), which checks the secret of every call, and the calls
//! of its clients.

use crate::security::Security;
use arrow_flight::flight_service_client::FlightServiceClient;
use arrow_flight::flight_service_server::{FlightService, FlightServiceServer};
use arrow_flight::{
    Action, ActionType, Criteria, Empty, FlightData, FlightDescriptor, FlightInfo, HandshakeRequest, HandshakeResponse,
    PollInfo, PutResult, SchemaResult, Ticket,
};
use bytes::Bytes;
use futures::stream::{self, BoxStream};
use prost::Message;
use std::time::Duration;
use tonic::transport::{Channel, Endpoint, Server};
use tonic::{Code, Request, Response, Status, Streaming};

pub(crate) type FrameStream = BoxStream<'static, Result<FlightData, Status>>;

/// What a coordinator or a worker answers.
#[tonic::async_trait]
pub(crate) trait Answers: Send + Sync + 'static {
    /// The answer to the action `kind`.
    async fn act(&self, kind: &str, body: Bytes) -> Result<Vec<u8>, Status>;

    /// The frames of `ticket`.
    async fn frames(&self, ticket: Bytes) -> Result<FrameStream, Status>;
}

pub(crate) struct Service<T> {
    pub answers: T,
    pub security: Security,
}

/// How often each side of a connection looks whether the other is there, and how long it waits for the answer.
const LOOKS_FOR_PEER: Duration = Duration::from_secs(5);
const PEER_ANSWERS: Duration = Duration::from_secs(10);

/// Whether the two are the same, in a time that tells only whether their lengths are.
fn same_secret(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && std::hint::black_box(a.iter().zip(b).fold(0, |different, (a, b)| different | (a ^ b))) == 0
}

impl<T> Service<T> {
    fn authorize<R>(&self, request: &Request<R>) -> Result<(), Status> {
        let given = request.metadata().get("authorization").map(|value| value.as_bytes());
        match given.and_then(|value| value.strip_prefix(b"Bearer ")) {
            Some(secret) if same_secret(secret, self.security.secret().as_bytes()) => Ok(()),
            _ => Err(Status::unauthenticated("the cluster secret is missing or wrong")),
        }
    }
}

impl<T: Answers> Service<T> {
    /// Serves on `listener` for as long as it is polled.
    pub async fn serve(self, listener: tokio::net::TcpListener) -> Result<(), tonic::transport::Error> {
        let tls = self.security.server();
        let service = FlightServiceServer::new(self)
            .max_decoding_message_size(usize::MAX)
            .max_encoding_message_size(usize::MAX);
        let mut server = Server::builder();
        if let Some(tls) = tls {
            server = server.tls_config(tls)?;
        }
        server
            // one request for each stream of each running query: one that waited for another to end could wait for ever
            .max_concurrent_streams(Some(u32::MAX))
            // a worker that was cut off must not go on with what its coordinator gave up, and may have run elsewhere
            .http2_keepalive_interval(Some(LOOKS_FOR_PEER))
            .http2_keepalive_timeout(Some(PEER_ANSWERS))
            .add_service(service)
            .serve_with_incoming(tonic::transport::server::TcpIncoming::from(listener).with_nodelay(Some(true)))
            .await
    }
}

fn unsupported<T>() -> Result<T, Status> {
    Err(Status::unimplemented("not a call of a cluster"))
}

#[tonic::async_trait]
impl<T: Answers> FlightService for Service<T> {
    type HandshakeStream = BoxStream<'static, Result<HandshakeResponse, Status>>;
    type ListFlightsStream = BoxStream<'static, Result<FlightInfo, Status>>;
    type DoGetStream = FrameStream;
    type DoPutStream = BoxStream<'static, Result<PutResult, Status>>;
    type DoExchangeStream = FrameStream;
    type DoActionStream = BoxStream<'static, Result<arrow_flight::Result, Status>>;
    type ListActionsStream = BoxStream<'static, Result<ActionType, Status>>;

    async fn do_get(&self, request: Request<Ticket>) -> Result<Response<Self::DoGetStream>, Status> {
        self.authorize(&request)?;
        let frames = self.answers.frames(request.into_inner().ticket).await?;
        Ok(Response::new(frames))
    }

    async fn do_action(&self, request: Request<Action>) -> Result<Response<Self::DoActionStream>, Status> {
        self.authorize(&request)?;
        let Action { r#type, body } = request.into_inner();
        let body = Bytes::from(self.answers.act(&r#type, body).await?);
        let answer = stream::once(async move { Ok(arrow_flight::Result { body }) });
        Ok(Response::new(Box::pin(answer)))
    }

    async fn handshake(
        &self,
        _: Request<Streaming<HandshakeRequest>>,
    ) -> Result<Response<Self::HandshakeStream>, Status> {
        unsupported()
    }
    async fn list_flights(&self, _: Request<Criteria>) -> Result<Response<Self::ListFlightsStream>, Status> {
        unsupported()
    }
    async fn get_flight_info(&self, _: Request<FlightDescriptor>) -> Result<Response<FlightInfo>, Status> {
        unsupported()
    }
    async fn poll_flight_info(&self, _: Request<FlightDescriptor>) -> Result<Response<PollInfo>, Status> {
        unsupported()
    }
    async fn get_schema(&self, _: Request<FlightDescriptor>) -> Result<Response<SchemaResult>, Status> {
        unsupported()
    }
    async fn do_put(&self, _: Request<Streaming<FlightData>>) -> Result<Response<Self::DoPutStream>, Status> {
        unsupported()
    }
    async fn do_exchange(&self, _: Request<Streaming<FlightData>>) -> Result<Response<Self::DoExchangeStream>, Status> {
        unsupported()
    }
    async fn list_actions(&self, _: Request<Empty>) -> Result<Response<Self::ListActionsStream>, Status> {
        unsupported()
    }
}

/// The client of another process of the cluster.
#[derive(Clone, Debug)]
pub(crate) struct Peer {
    client: FlightServiceClient<Channel>,
    authorization: tonic::metadata::MetadataValue<tonic::metadata::Ascii>,
}

impl Peer {
    /// The process at `address`, which is connected to when it is first called.
    pub fn new(address: &str, security: &Security) -> Result<Self, Status> {
        let mut endpoint = Endpoint::from_shared(format!("{}://{address}", security.scheme()))
            .map_err(|error| Status::invalid_argument(format!("{address}: {error}")))?
            // with the TLS handshake, also on a machine that is busy with queries
            .connect_timeout(Duration::from_secs(15))
            // what a stream may send before it is read; the connection's window is all it may have, as a stream that
            // is not read yet must not hold up the others
            .initial_stream_window_size(Some(2 << 20))
            .initial_connection_window_size(Some(i32::MAX as u32))
            // a peer that is gone without a word is noticed
            .http2_keep_alive_interval(LOOKS_FOR_PEER)
            .keep_alive_timeout(PEER_ANSWERS);
        if let Some(tls) = security.client() {
            endpoint = endpoint
                .tls_config(tls)
                .map_err(|error| Status::invalid_argument(format!("the cluster's TLS: {}", reason(&error))))?;
        }
        let client = FlightServiceClient::new(endpoint.connect_lazy())
            .max_decoding_message_size(usize::MAX)
            .max_encoding_message_size(usize::MAX);
        let mut authorization = tonic::metadata::MetadataValue::try_from(format!("Bearer {}", security.secret()))
            .map_err(|_| Status::invalid_argument("the cluster secret is not printable ASCII"))?;
        authorization.set_sensitive(true);
        Ok(Self { client, authorization })
    }

    fn request<T>(&self, message: T) -> Request<T> {
        let mut request = Request::new(message);
        request
            .metadata_mut()
            .insert("authorization", self.authorization.clone());
        request
    }

    /// Asks for the action `kind`, and waits for its answer.
    pub async fn act<A: Message + Default>(&self, kind: &str, body: &impl Message) -> Result<A, Status> {
        let action = Action {
            r#type: kind.to_string(),
            body: body.encode_to_vec().into(),
        };
        let mut answers = self.client.clone().do_action(self.request(action)).await?.into_inner();
        let answer = answers
            .message()
            .await?
            .ok_or_else(|| Status::internal("an action without an answer"))?;
        A::decode(answer.body).map_err(|error| Status::internal(format!("an unreadable answer: {error}")))
    }

    /// The frames of `ticket`.
    pub async fn frames(&self, ticket: &crate::wire::StreamTicket) -> Result<Streaming<FlightData>, Status> {
        let ticket = Ticket {
            ticket: ticket.encode_to_vec().into(),
        };
        Ok(self.client.clone().do_get(self.request(ticket)).await?.into_inner())
    }
}

/// What `error` says, down to its cause: that of a connection that failed is several errors deep.
pub(crate) fn reason(error: &(dyn std::error::Error + 'static)) -> String {
    let mut said = match error.downcast_ref::<Status>() {
        Some(status) => status.message().to_string(),
        None => error.to_string(),
    };
    let mut cause = error.source();
    while let Some(error) = cause {
        let more = error.to_string();
        if !said.contains(&more) {
            said = format!("{said}: {more}");
        }
        cause = error.source();
    }
    said
}

/// Whether `status` says that the process called is gone, or cannot be reached.
pub(crate) fn is_gone(status: &Status) -> bool {
    matches!(
        status.code(),
        Code::Unavailable | Code::Unknown | Code::Cancelled | Code::DeadlineExceeded
    )
}

#[cfg(test)]
mod tests {
    use super::same_secret;

    #[test]
    fn secrets_are_compared_whole() {
        assert!(same_secret(b"abc", b"abc"));
        assert!(!same_secret(b"abc", b"abd"));
        assert!(!same_secret(b"abc", b"ab"));
    }
}
