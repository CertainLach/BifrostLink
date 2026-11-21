use std::collections::hash_map::Entry;
use std::collections::{HashMap, VecDeque};
use std::hash::Hash;
use std::marker::PhantomData;
use std::sync::{Arc, RwLock, Weak};

use crate::callback::notification::NotificationHandler;
use crate::callback::request::RequestHandler;
use crate::connection::{Connection, ConnectionMessage};
use crate::error::{ErrorT, ListenerForYourRequestHasBeenDeadError, ResponseError};
use crate::event::RootEvent;
use crate::internal_handlers::{
	AddForwarded, CancelRequest, InternalNotification, RemoveForwarded, ResourceDropped,
	UpdateForwarded,
};
use crate::packet::{OpaquePacketWrapper, OutgoingMessage, RequestId};
use crate::resource::{self, Cleanup, RegisterResources, ResourceId};
// use crate::polling::notification::OpaquePollingNotification;
// use crate::polling::request::OpaquePollingRequest;
use crate::route::{RouteEvent, RouteSet, Rtt};
use crate::util::AbortOnDrop;
use crate::{
	AddressT, Config, ConfigExt, IncomingNotification, IncomingRequest, Notification,
	OutgoingNotification, OutgoingRequest, Port,
};
use async_fn_traits::AsyncFn2;
use async_trait::async_trait;
use bytes::Bytes;
use futures::Future;
use serde::Serialize;

use serde::de::DeserializeOwned;
use tokio::sync::mpsc::error::SendError;
use tokio::sync::mpsc::unbounded_channel;
use tokio::sync::mpsc::UnboundedSender as Sender;
use tokio::sync::{broadcast, oneshot};
use tokio::task::AbortHandle;
use tracing::{debug, warn};

pub(crate) struct RpcInner<C: Config> {
	me: C::Address,
	set: RouteSet<C::Address>,
	#[allow(dead_code)]
	abort: AbortOnDrop,
	tx: Sender<RootEvent<C::Address>>,
	connections: Vec<Connection<C::Address>>,
	request_handler: HashMap<u16, Arc<dyn RequestHandler<C>>>,
	// TODO: Should requester to be a second map key here?
	running_requests: HashMap<(C::Address, RequestId), AbortHandle>,

	// pub(crate) polling_request_handler:
	// 	HashMap<&'static str, Sender<OpaquePollingRequest<C::Address>>>,
	notification_handler: HashMap<u16, Arc<dyn NotificationHandler<C>>>,
	// pub(crate) polling_notification_handler:
	// 	HashMap<&'static str, Sender<OpaquePollingNotification<C>>>,
	connect_tx: broadcast::Sender<C::Address>,

	responses: HashMap<RequestId, PendingResponse<C>>,

	last_request_id: u64,

	/// C::Address is kept so we can drop resources on peer disconnection.
	resources: HashMap<ResourceId, (C::Address, Cleanup)>,

	parked: HashMap<C::Address, VecDeque<Bytes>>,
}

struct PendingResponse<C: Config> {
	target: C::Address,
	complete: oneshot::Sender<Result<C::EncodedData, C::Error>>,
}

const PARKED_LIMIT: usize = 4096;
const MAX_REQUEST_ID: u64 = (1 << 53) - 1;

pub struct CancelRequestGuard<C: Config> {
	me: C::Address,
	to: C::Address,
	rid: RequestId,
	tx: tokio::sync::mpsc::UnboundedSender<RootEvent<C::Address>>,
	defused: bool,
}
impl<C: Config> CancelRequestGuard<C> {
	pub fn defuse(&mut self) {
		self.defused = true;
	}
}
impl<C: Config> Drop for CancelRequestGuard<C> {
	fn drop(&mut self) {
		if self.defused {
			return;
		};

		let _ = self.tx.send(
			C::encode_notification(
				self.me.clone(),
				self.to.clone(),
				InternalNotification::<C::Address>::CancelRequest(CancelRequest {
					rid: self.rid.clone(),
				}),
			)
			.into(),
		);
	}
}

impl<C: Config> RpcInner<C> {
	fn register_request_handler<R, F>(
		&mut self,
		cancellable: bool,
		handler: impl Fn(C::Address, R) -> F + Sync + Send + 'static,
	) where
		C::Error: Into<ResponseError> + ErrorT,
		R: IncomingRequest + Sync + Send + 'static + DeserializeOwned,
		R::Response: Serialize,
		F: Future<Output = Result<R::Response, C::Error>> + Send + 'static,
	{
		struct CallbackRequestHandler<C: Config, R, H> {
			me: C::Address,
			tx: Sender<RootEvent<C::Address>>,
			handler: Box<H>,
			cancellable: bool,
			_marker: PhantomData<fn(C, R)>,
		}
		#[async_trait]
		impl<C, R, F, H> RequestHandler<C> for CallbackRequestHandler<C, R, H>
		where
			C: Config,
			R: IncomingRequest + Send + Sync + 'static + DeserializeOwned,
			R::Response: Serialize,
			F: Future<Output = Result<R::Response, C::Error>> + Send + 'static,
			H: Fn(C::Address, R) -> F + Send + Sync + 'static,
			C::Address: AddressT + 'static,
			C::Error: Send + Sync + 'static,
		{
			fn cancel_safe(&self) -> bool {
				self.cancellable
			}
			async fn handle(
				&self,
				packet_source: C::Address,
				request: C::EncodedData,
				rid: &RequestId,
				respond_to: C::Address,
			) -> (OutgoingMessage<C::Address>, RegisterResources<C::Address>) {
				let make = resource::drop_notifier::<C>(
					self.me.clone(),
					packet_source.clone(),
					self.tx.clone(),
				);
				let request = match resource::with_decode(make, || C::decode_data(request)) {
					Ok(v) => v,
					Err(e) => {
						return (
							C::encode_error_response(
								rid.to_owned(),
								self.me.clone(),
								respond_to.clone(),
								format!("failed to parse request: {e}"),
							),
							RegisterResources {
								holder: respond_to,
								items: vec![],
							},
						);
					}
				};
				match (self.handler)(packet_source, request).await {
					Ok(response) => {
						let (msg, parked) = resource::with_encode(|| {
							C::encode_response(
								rid.to_owned(),
								self.me.clone(),
								respond_to.clone(),
								response,
							)
						});
						return (
							msg,
							RegisterResources {
								holder: respond_to,
								items: parked,
							},
						);
					}
					Err(e) => {
						return (
							C::encode_error_response(
								rid.to_owned(),
								self.me.clone(),
								respond_to.clone(),
								e.into().0,
							),
							RegisterResources {
								holder: respond_to,
								items: vec![],
							},
						)
					}
				}
			}
		}
		// self.request_handler
		match self.request_handler.entry(R::name()) {
			Entry::Occupied(_) => panic!("request handler is already defined"),
			Entry::Vacant(v) => v.insert(Arc::new(CallbackRequestHandler {
				handler: Box::new(handler),
				me: self.me.clone(),
				tx: self.tx.clone(),
				cancellable,
				_marker: PhantomData,
			})),
		};
	}
	fn register_notification_handler<
		R: Notification + 'static + DeserializeOwned,
		H: AsyncFn2<C::Address, R, Output = Result<(), C::Error>> + Sync + Send + 'static,
	>(
		&mut self,
		handler: H,
		blocking: bool,
	) where
		for<'a> H::OutputFuture: Send,
	{
		assert_ne!(R::name(), 0, "notification id 0 is reserved");
		struct CallbackNotificationHandler<C: Config, R, H> {
			blocking: bool,
			me: C::Address,
			tx: Sender<RootEvent<C::Address>>,
			handler: Box<H>,
			_marker: PhantomData<fn(R, C)>,
		}
		#[async_trait]
		impl<
				R,
				H: AsyncFn2<C::Address, R, Output = Result<(), C::Error>> + Sync + Send + 'static,
				C,
			> NotificationHandler<C> for CallbackNotificationHandler<C, R, H>
		where
			C: Config,
			R: Notification + 'static + DeserializeOwned,
			for<'a> H::OutputFuture: Send,
		{
			fn blocking(&self) -> bool {
				self.blocking
			}
			async fn handle(&self, packet_source: C::Address, request: C::EncodedData) {
				let make = resource::drop_notifier::<C>(
					self.me.clone(),
					packet_source.clone(),
					self.tx.clone(),
				);
				let request = match resource::with_decode(make, || C::decode_data::<R>(request)) {
					Ok(v) => v,
					Err(e) => {
						warn!("failed to parse notification: {e}");
						return;
					}
				};
				match (self.handler)(packet_source, request).await {
					Ok(()) => {}
					Err(err) => {
						warn!("failed to handle notification: {err}");
						return;
					}
				}
			}
		}
		// self.request_handler
		match self.notification_handler.entry(R::name()) {
			Entry::Occupied(_) => panic!("request handler is already defined"),
			Entry::Vacant(v) => v.insert(Arc::new(CallbackNotificationHandler::<C, _, _> {
				blocking,
				me: self.me.clone(),
				tx: self.tx.clone(),
				handler: Box::new(handler),
				_marker: PhantomData,
			})),
		};
	}
	fn remove_direct(&mut self, to: C::Address)
	where
		C::Address: Hash + Eq + Clone,
	{
		let Some(pos) = self.connections.iter().position(|conn| conn.address == to) else {
			return;
		};
		self.connections.remove(pos);
		let events = self.set.remove_neighbor(to);
		self.apply(events);
	}
	/// Removes the direct connection to `to`, but only if its port is dead.
	///
	/// [`ConnectionEnding`] is queued by the connection pump and processed
	/// asynchronously; if the connection was already replaced by a new one for
	/// the same address, the stale event must not tear the replacement down.
	fn remove_direct_dead(&mut self, to: C::Address)
	where
		C::Address: Hash + Eq + Clone,
	{
		let Some(pos) = self
			.connections
			.iter()
			.position(|conn| conn.address == to && conn.sender.is_closed())
		else {
			return;
		};
		self.connections.remove(pos);
		let events = self.set.remove_neighbor(to);
		self.apply(events);
	}
	fn connection(&self, address: &C::Address) -> Option<&Connection<C::Address>> {
		self.connections
			.iter()
			.find(|connection| connection.address == *address)
	}
	fn forwarder_for(&self, address: &C::Address) -> Option<&Connection<C::Address>> {
		self.connection(&self.set.next_hop(address)?)
	}
	fn deliver(&mut self, to: C::Address, message: Bytes) {
		let Some(sender) = self
			.forwarder_for(&to)
			.map(|forwarder| forwarder.sender.clone())
		else {
			self.park(to, message);
			return;
		};
		if !self.send_parked(&to, &sender) {
			self.park(to, message);
			return;
		}
		if let Err(SendError(message)) = sender.send(message) {
			self.park(to, message);
		}
	}
	fn flush_parked(&mut self, to: C::Address) {
		if !self.parked.contains_key(&to) {
			return;
		}
		let Some(sender) = self
			.forwarder_for(&to)
			.map(|forwarder| forwarder.sender.clone())
		else {
			return;
		};
		self.send_parked(&to, &sender);
	}
	fn send_parked(&mut self, to: &C::Address, sender: &Sender<Bytes>) -> bool {
		let Some(mut held) = self.parked.remove(to) else {
			return true;
		};
		debug!(
			"route to {to:?} appeared, sending {} held messages",
			held.len()
		);
		while let Some(message) = held.pop_front() {
			if let Err(SendError(message)) = sender.send(message) {
				held.push_front(message);
				self.parked.insert(to.clone(), held);
				return false;
			}
		}
		true
	}
	fn park(&mut self, to: C::Address, message: Bytes) {
		let held = self.parked.entry(to.clone()).or_default();
		if held.len() >= PARKED_LIMIT {
			warn!(
				"no route to {to:?} and {PARKED_LIMIT} messages already waiting for one, dropping"
			);
			return;
		}
		if held.is_empty() {
			debug!("no route to {to:?}, holding messages until one appears");
		}
		held.push_back(message);
	}
	fn notify<T: OutgoingNotification>(&mut self, to: C::Address, notification: T) {
		let (msg, parked) = resource::with_encode(|| {
			C::encode_notification(self.me.clone(), to.clone(), notification)
		});
		self.handle_register_resources(RegisterResources {
			holder: to,
			items: parked,
		});
		self.tx.send(msg.into()).expect("not closed");
	}

	pub fn complete_response(
		&mut self,
		from: C::Address,
		id: RequestId,
		data: Result<C::EncodedData, C::Error>,
	) {
		let Entry::Occupied(pending) = self.responses.entry(id.clone()) else {
			warn!("completed already timed out request: {id:?}");
			return;
		};
		if data.is_ok() && pending.get().target != from {
			warn!(
				"response to {id:?} came from {from:?} instead of {:?}",
				pending.get().target
			);
			return;
		}
		if pending.remove().complete.send(data).is_err() {
			warn!("failed to complete response");
		};
	}

	// If CancelRequestGuard is dropped, then the inflight request is
	// cancelled; Sender is removed, and remote server will receive request
	// cancellation message.
	pub fn request<T>(
		&mut self,
		to: C::Address,
		request: T,
	) -> (
		oneshot::Receiver<Result<C::EncodedData, C::Error>>,
		CancelRequestGuard<C>,
	)
	where
		T: OutgoingRequest + Serialize,
	{
		let id = loop {
			self.last_request_id = self.last_request_id % MAX_REQUEST_ID + 1;
			let id = RequestId(self.last_request_id);
			if !self.responses.contains_key(&id) {
				break id;
			}
		};

		let (complete, pending) = oneshot::channel();
		// TODO: If request target is dead, all the responses for it should be dropped.
		self.responses.insert(
			id.clone(),
			PendingResponse {
				target: to.clone(),
				complete,
			},
		);
		let (msg, parked) = resource::with_encode(|| {
			C::encode_request(self.me.clone(), to.clone(), id.clone(), request)
		});
		for (resource_id, cleanup) in parked {
			self.resources.insert(resource_id, (to.clone(), cleanup));
		}
		self.tx.send(msg.into()).expect("not closed");
		(
			pending,
			CancelRequestGuard {
				me: self.me.clone(),
				tx: self.tx.clone(),
				to,
				rid: id.clone(),
				defused: false,
			},
		)
	}
	fn respond_with_error(&mut self, rid: RequestId, to: C::Address, error: &str) {
		self.tx
			.send(C::encode_error_response(rid, self.me.clone(), to, error).into())
			.expect("not closed")
	}
	fn add_direct(&mut self, to: C::Address, port: Port, rtt: Rtt) {
		if self.connections.iter().any(|c| c.address == to) {
			warn!("connection is already added: {to:?}");
			return;
		}

		let connection = Connection::new(to.clone(), port, self.tx.clone());
		self.connections.push(connection);
		let events = self.set.add_neighbor(to, rtt);
		self.apply(events);
	}

	fn apply(&mut self, events: Vec<RouteEvent<C::Address>>) {
		for event in events {
			match event {
				RouteEvent::Reachable(to) => {
					self.tx
						.send(RootEvent::NotifyConnectionWaiters(to))
						.expect("not closed");
				}
				RouteEvent::Unreachable(to) => self.on_unreachable(to),
				RouteEvent::Advertise {
					neighbor,
					to,
					rtt,
					path,
				} => self.send_route(
					neighbor,
					InternalNotification::AddForwarded(AddForwarded { to, rtt, path }),
				),
				RouteEvent::Update {
					neighbor,
					to,
					rtt,
					path,
				} => self.send_route(
					neighbor,
					InternalNotification::UpdateForwarded(UpdateForwarded { to, rtt, path }),
				),
				RouteEvent::Withdraw { neighbor, to } => self.send_route(
					neighbor,
					InternalNotification::RemoveForwarded(RemoveForwarded { to }),
				),
			}
		}
	}
	fn send_route(&self, neighbor: C::Address, notification: InternalNotification<C::Address>) {
		let Some(connection) = self.connection(&neighbor) else {
			return;
		};
		let message = C::encode_notification(self.me.clone(), neighbor, notification).message;
		if connection.sender.send(message).is_err() {
			debug!("route update for {:?} lost: port closed", connection.address);
		}
	}
	fn on_unreachable(&mut self, to: C::Address) {
		self.responses.retain(|_, pending| pending.target != to);
		let cleanups: Vec<Cleanup> = {
			let dead: Vec<ResourceId> = self
				.resources
				.iter()
				.filter(|(_, (holder, _))| *holder == to)
				.map(|(id, _)| *id)
				.collect();
			dead.into_iter()
				.filter_map(|id| self.resources.remove(&id).map(|(_, c)| c))
				.collect()
		};
		for cleanup in cleanups {
			cleanup();
		}
	}
	fn received_add_forwarded(&mut self, source: C::Address, add: AddForwarded<C::Address>) {
		let events = self.set.advertised(source, add.to, add.rtt, add.path);
		self.apply(events);
	}
	fn received_update_forwarded(
		&mut self,
		source: C::Address,
		update: UpdateForwarded<C::Address>,
	) {
		let events = self.set.updated(source, update.to, update.rtt, update.path);
		self.apply(events);
	}
	fn received_remove_forwarded(
		&mut self,
		source: C::Address,
		remove: RemoveForwarded<C::Address>,
	) {
		let events = self.set.withdrawn(source, remove.to);
		self.apply(events);
	}
	fn received_cancel_request(&mut self, source: C::Address, cancel: CancelRequest) {
		if let Some(handle) = self.running_requests.remove(&(source, cancel.rid)) {
			handle.abort();
		}
	}
	fn received_resource_dropped(&mut self, source: C::Address, dropped: ResourceDropped) {
		let cleanup = {
			match self.resources.remove(&dropped.id) {
				Some((holder, cleanup)) if holder == source => Some(cleanup),
				Some((holder, cleanup)) => {
					self.resources.insert(dropped.id, (holder, cleanup));
					warn!("ResourceDropped from non-holder {source:?}");
					None
				}
				None => None,
			}
		};
		if let Some(cleanup) = cleanup {
			cleanup();
		}
	}

	fn handle_internal_notification(
		&mut self,
		source: C::Address,
		internal: InternalNotification<C::Address>,
	) {
		match internal {
			InternalNotification::AddForwarded(add_forwarded) => {
				self.received_add_forwarded(source, add_forwarded)
			}
			InternalNotification::UpdateForwarded(update_forwarded) => {
				self.received_update_forwarded(source, update_forwarded);
			}
			InternalNotification::RemoveForwarded(remove_forwarded) => {
				self.received_remove_forwarded(source, remove_forwarded);
			}
			InternalNotification::CancelRequest(cancel_request) => {
				self.received_cancel_request(source, cancel_request);
			}
			InternalNotification::ResourceDropped(resource_dropped) => {
				self.received_resource_dropped(source, resource_dropped);
			}
		}
	}
	pub fn handle_register_resources(&mut self, reg: RegisterResources<C::Address>) {
		for (id, cleanup) in reg.items {
			self.resources.insert(id, (reg.holder.clone(), cleanup));
		}
	}
}

async fn handle_connection_message<C: Config>(inner: Rpc<C>, input: ConnectionMessage<C::Address>) {
	let inner = inner.inner;
	let original_message = input.message.clone();
	let (opaque, data) = match C::decode_headers(input.message) {
		Ok(v) => v,
		Err(e) => {
			warn!("malformed incoming packet: {e}");
			return;
		}
	};
	let me = inner.read().expect("read").me.clone();
	let tx = inner.read().expect("read").tx.clone();
	match &opaque {
		OpaquePacketWrapper::Response {
			rid,
			response_from,
			request_origin,
			error,
		} => {
			if !inner
				.read()
				.expect("read")
				.set
				.may_be_forwarder_for(&input.packet_source, response_from)
			{
				warn!(
					"messages from {:?} can't be forwarded through {:?}",
					response_from, input.packet_source,
				);
				return;
			}
			if request_origin == &me {
				let mut read = inner.write().expect("read");
				read.complete_response(
					response_from.clone(),
					rid.to_owned(),
					match error {
						Some(e) => Err(ResponseError(e.to_owned()).into()),
						None => Ok(data),
					},
				);
				return;
			}
			let inner = inner.write().expect("write");
			let Some(forwarder) = inner.forwarder_for(request_origin) else {
				warn!("could not forward packet: {opaque:?}");
				return;
			};
			if forwarder.sender.send(original_message).is_err() {
				warn!("failed to forward");
			};
		}
		OpaquePacketWrapper::Request {
			sender,
			receiver,
			request,
			response,
		} => {
			let response = response.clone();
			if !inner
				.read()
				.expect("read")
				.set
				.may_be_forwarder_for(&input.packet_source, sender)
			{
				warn!(
					"messages from {:?} can't be forwarded through {:?}",
					sender, input.packet_source,
				);
				return;
			}
			if receiver == &me {
				if let Some(response) = response.clone() {
					// TODO: Handler enum?
					let (
						request_handler,
						// polling_handler,
					) = {
						let read = inner.read().expect("read");
						(
							read.request_handler.get(request).cloned(),
							// read.polling_request_handler.get(request.as_str()).cloned(),
						)
					};
					if let Some(handler) = request_handler {
						let sender = sender.clone();
						let cancel_safe = handler.cancel_safe();
						let rid = response.rid.clone();
						let task = tokio::task::spawn({
							let inner = inner.clone();
							let rid = rid.clone();
							let sender = sender.clone();
							async move {
								let (response_msg, resources) = handler
									.handle(sender.clone(), data, &response.rid, sender.clone())
									.await;
								if tx.send(response_msg.into()).is_err() {
									warn!("failed to send response");
								};
								let mut inner = inner.write().expect("write");

								inner.running_requests.remove(&(sender, rid));
								inner.handle_register_resources(resources);
							}
						});
						if cancel_safe {
							let handle = task.abort_handle();
							inner
								.write()
								.expect("write")
								.running_requests
								.insert((sender, rid), handle);
						}
					// TODO: timeout/cancel
					}
					/*else if let Some(polling_handler) = polling_handler {
						let ptx = polling_handler.clone();
						let (rtx, rrx) = oneshot::channel();
						let message = input.message.clone();
						if let Err(SendError(poll)) = ptx.send(OpaquePollingRequest {
							from: sender.clone(),
							id: response.rid.clone(),
							request: Some(message),
							respond: Some(rtx),
						}) {
							poll.respond_err::<C::Error>(From::from(
								ListenerForYourRequestHasBeenDeadError,
							));
							return;
						};

						let response = response.clone();
						let sender = sender.clone();

						tokio::task::spawn(async move {
							let response = match rrx.await {
								Ok(v) => v,
								Err(_) => {
									if tx
										.send(
											C::encode_error_response(
												response.rid,
												sender.clone(),
												"no response for polling request".to_string(),
											)
											.into(),
										)
										.is_err()
									{
										warn!("failed to send response");
									};
									return;
								}
							};
							if tx.send(response.into()).is_err() {
								warn!("failed to send response");
							};
						});
					// TODO: timeout/cancel
					} */
					else {
						warn!("no handler found for {request} request");
						if tx
							.send(
								C::encode_error_response(
									response.rid,
									me,
									sender.clone(),
									format!("no handler defined for {request}"),
								)
								.into(),
							)
							.is_err()
						{
							warn!("failed to send response");
						};
					}
				} else if *request == 0 {
					let Ok(internal) = C::decode_data::<InternalNotification<C::Address>>(data)
					else {
						warn!("received malformed internal notification from {sender:?}");
						return;
					};
					let mut write = inner.write().expect("write");
					write.handle_internal_notification(sender.clone(), internal);
				} else {
					let (
						notification_handler,
						// polling_notification_handler,
					) = {
						let read = inner.read().expect("read");
						(
							read.notification_handler.get(request).cloned(),
							// read.polling_notification_handler
							// 	.get(request.as_str())
							// 	.cloned(),
						)
					};
					if let Some(handler) = notification_handler {
						let sender = sender.clone();
						let is_blocking = handler.blocking();
						let task = tokio::task::spawn(async move {
							let _response = handler.handle(sender.clone(), data).await;
						});
						if is_blocking {
							if let Err(e) = task.await {
								warn!("blocking notification handler failed: {e:?}");
							};
						}
					// TODO: timeout/cancel
					}
					/*else if let Some(polling_handler) = polling_notification_handler {
						let ptx = polling_handler.clone();
						if ptx
							.send(OpaquePollingNotification {
								from: sender.clone(),
								request: input.message.clone(),
							})
							.is_err()
						{
							warn!("polling notification listener dead");
							return;
						};
					}*/
					else {
						warn!("no handler found for {request} notification")
					}
				}
				return;
			}
			let mut inner = inner.write().expect("write");
			let Some(forwarder) = inner.forwarder_for(receiver) else {
				if let Some(response) = response.clone() {
					inner.respond_with_error(
						response.rid,
						sender.clone(),
						"could not forward message: no connection",
					);
				};
				warn!("could not forward packet: {opaque:?}");
				return;
			};
			if forwarder.sender.send(original_message.clone()).is_err() {
				warn!("failed to forward");
			};
		}
	}
}

pub struct WeakRpc<C: Config> {
	inner: Weak<RwLock<RpcInner<C>>>,
}
impl<C: Config> Clone for WeakRpc<C> {
	fn clone(&self) -> Self {
		Self {
			inner: self.inner.clone(),
		}
	}
}
impl<C: Config> WeakRpc<C> {
	pub fn upgrade(self) -> Option<Rpc<C>> {
		Some(Rpc {
			inner: self.inner.upgrade()?,
		})
	}
}

pub struct Remote<C: Config> {
	rpc: Rpc<C>,
	address: C::Address,
}
impl<C: Config> Remote<C> {
	pub async fn request<T: OutgoingRequest + Serialize>(
		&self,
		request: T,
	) -> Result<T::Response, C::Error>
	where
		T::Response: DeserializeOwned,
	{
		self.rpc.request(self.address.clone(), request).await
	}
	pub async fn wait_for_connection(&self) -> Result<(), WaitError> {
		self.rpc.wait_for_connection_to(self.address.clone()).await
	}
	pub fn notify<T: OutgoingNotification>(&self, notification: &T) {
		self.rpc.notify(self.address.clone(), notification);
	}

	pub fn rpc(&self) -> Rpc<C> {
		self.rpc.clone()
	}
}

impl<C: Config> Clone for Remote<C> {
	fn clone(&self) -> Self {
		Self {
			rpc: self.rpc.clone(),
			address: self.address.clone(),
		}
	}
}

pub struct Rpc<C: Config> {
	pub(crate) inner: Arc<RwLock<RpcInner<C>>>,
}
impl<C: Config> Clone for Rpc<C> {
	fn clone(&self) -> Self {
		Self {
			inner: self.inner.clone(),
		}
	}
}
impl<C: Config> Rpc<C> {
	pub fn downgrade(self) -> WeakRpc<C> {
		WeakRpc {
			inner: Arc::downgrade(&self.inner),
		}
	}
	/// This node's own address.
	pub fn me(&self) -> C::Address {
		self.inner.read().expect("read").me.clone()
	}
}

impl<C: Config> Rpc<C>
where
	C::Error: From<serde_json::Error>,
{
	pub fn register_request_handler<
		R: IncomingRequest + Sync + Send + 'static + DeserializeOwned,
		F: Future<Output = Result<R::Response, C::Error>> + Send + 'static,
	>(
		&self,
		cancellable: bool,
		handler: impl Fn(C::Address, R) -> F + Sync + Send + 'static,
	) where
		R::Response: Serialize,
	{
		let mut inner = self.inner.write().expect("write");
		inner.register_request_handler(cancellable, handler)
	}
	pub fn register_notification_handler<
		R: IncomingNotification + 'static,
		H: AsyncFn2<C::Address, R, Output = Result<(), C::Error>> + Sync + Send + 'static,
	>(
		&self,
		handler: H,
	) where
		for<'a> H::OutputFuture: 'static + Send,
	{
		let mut inner = self.inner.write().expect("write");
		inner.register_notification_handler(handler, false)
	}

	/// Only use for requests, which should be done on the current state of network, can't be
	/// processed in parallel, and executed very fast
	pub fn register_blocking_notification_handler<
		R: IncomingNotification + 'static,
		H: AsyncFn2<C::Address, R, Output = Result<(), C::Error>> + Sync + Send + 'static,
	>(
		&self,
		handler: H,
	) where
		for<'a> H::OutputFuture: Send,
	{
		let mut inner = self.inner.write().expect("write");
		inner.register_notification_handler(handler, true)
	}
	pub fn new(me: C::Address) -> Self {
		let (etx, mut erx) = unbounded_channel::<RootEvent<C::Address>>();
		let (connection_tx, _) = broadcast::channel(1000);
		let connection_tx2 = connection_tx.clone();
		let set = RouteSet::new(me.clone());

		let (set_pending, get_pending) = tokio::sync::oneshot::channel();
		let join_handle = tokio::spawn(async move {
			let inner: Arc<RwLock<RpcInner<C>>> =
				get_pending.await.map_err(|_| ()).expect("get pending");
			while let Some(erx) = erx.recv().await {
				match erx {
					RootEvent::NotifyConnectionWaiters(addr) => {
						inner.write().expect("write").flush_parked(addr.clone());
						let _ = connection_tx.send(addr);
					}
					RootEvent::ConnectionMessage(input) => {
						handle_connection_message(
							Rpc {
								inner: inner.clone(),
							},
							input,
						)
						.await;
					}
					RootEvent::ConnectionEnding(ending) => {
						let mut inner = inner.write().expect("write");
						inner.remove_direct_dead(ending.from)
					}

					RootEvent::OutgoingMessage(out) => {
						inner.write().expect("write").deliver(out.to, out.message);
					}
				}
			}
			warn!("rpc worker finished")
		});
		let abort = AbortOnDrop(join_handle.abort_handle());
		let inner = Arc::new(RwLock::new(RpcInner {
			me,
			set,
			connections: Vec::new(),
			abort,
			tx: etx,
			request_handler: Default::default(),
			// polling_request_handler: Default::default(),
			running_requests: HashMap::new(),
			notification_handler: Default::default(),
			// polling_notification_handler: Default::default(),
			responses: Default::default(),
			connect_tx: connection_tx2,
			last_request_id: Default::default(),
			resources: Default::default(),
			parked: Default::default(),
		}));
		set_pending
			.send(inner.clone())
			.map_err(|_| ())
			.expect("set_pending");
		Self {
			inner: inner.clone(),
		}
	}
	pub fn remove_direct(&self, to: C::Address) {
		let mut inner = self.inner.write().expect("read");
		inner.remove_direct(to);
	}
	pub fn add_direct(&self, to: C::Address, port: Port, rtt: Rtt) {
		let mut inner = self.inner.write().expect("read");
		inner.add_direct(to, port, rtt);
	}
	pub fn notify<T: OutgoingNotification>(&self, to: C::Address, notification: &T) {
		let mut inner = self.inner.write().expect("write");
		inner.notify(to, notification)
	}

	pub async fn request<T: OutgoingRequest + Serialize>(
		&self,
		to: C::Address,
		request: T,
	) -> Result<T::Response, C::Error>
	where
		T::Response: DeserializeOwned,
	{
		let (ch, _cancel_guard, me, tx) = {
			let mut inner = self.inner.write().expect("read");
			let me = inner.me.clone();
			let tx = inner.tx.clone();
			let (ch, guard) = inner.request(to.clone(), request);
			(ch, guard, me, tx)
		};
		let res = ch.await;
		match res {
			Ok(Ok(v)) => {
				let make = resource::drop_notifier::<C>(me, to, tx);
				match resource::with_decode(make, || C::decode_data(v)) {
					Ok(v) => Ok(v),
					Err(e) => Err(e),
				}
			}
			Ok(Err(e)) => Err(e),
			Err(_) => Err(From::from(ListenerForYourRequestHasBeenDeadError)),
		}
	}

	pub async fn wait_for_connection_to(&self, address: C::Address) -> Result<(), WaitError> {
		let mut wait = {
			let inner = self.inner.write().expect("write");
			let listener = inner.connect_tx.subscribe();
			if inner.set.has(&address) {
				return Ok(());
			}
			listener
		};
		loop {
			match wait.recv().await {
				Ok(a) if a == address => return Ok(()),
				Ok(_) => {}
				Err(_) => return Err(WaitError),
			}
		}
	}

	pub fn remote(&self, address: C::Address) -> Remote<C> {
		Remote {
			rpc: self.clone(),
			address,
		}
	}
}

pub struct WaitError;

#[cfg(test)]
mod tests {
	use std::time::Duration;

	use serde::{Deserialize, Serialize};
	use tokio::sync::mpsc::unbounded_channel;
	use tokio::time::{sleep, timeout};

	use bytes::Bytes;
	use tokio::sync::mpsc::UnboundedReceiver;

	use super::MAX_REQUEST_ID;
	use crate::packet::{OpaquePacketWrapper, RequestId};
	use crate::testing::{connect, link, linked, TestConfig};
	use crate::{notification, request, Config, ConfigExt, Port, Rpc, Rtt};

	#[derive(Serialize, Deserialize)]
	struct Ping(u64);
	request!((0x3000) Ping => u64);

	#[derive(Serialize, Deserialize)]
	struct Seen(u64);
	notification!((0x3001) Seen);

	const WAIT: Duration = Duration::from_secs(5);

	fn answering(rpc: &Rpc<TestConfig>) {
		rpc.register_request_handler(false, |_src: u32, ping: Ping| async move { Ok(ping.0 + 1) });
	}

	#[tokio::test]
	async fn request_waits_for_route() {
		let a = Rpc::<TestConfig>::new(1);
		let b = Rpc::<TestConfig>::new(2);
		answering(&b);

		let pending = tokio::spawn({
			let a = a.clone();
			async move { a.request(2, Ping(1)).await }
		});
		sleep(Duration::from_millis(50)).await;
		assert!(!pending.is_finished());

		link(&a, &b);
		let answer = timeout(WAIT, pending)
			.await
			.expect("answered")
			.expect("joined");
		assert_eq!(answer.expect("response"), 2);
	}

	#[tokio::test]
	async fn request_waits_for_reconnect() {
		let (a, b) = linked();
		answering(&b);
		assert_eq!(a.request(2, Ping(1)).await.expect("response"), 2);

		a.remove_direct(2);
		b.remove_direct(1);
		let pending = tokio::spawn({
			let a = a.clone();
			async move { a.request(2, Ping(5)).await }
		});
		sleep(Duration::from_millis(50)).await;
		assert!(!pending.is_finished());

		link(&a, &b);
		let answer = timeout(WAIT, pending)
			.await
			.expect("answered")
			.expect("joined");
		assert_eq!(answer.expect("response"), 6);
	}

	#[tokio::test]
	async fn held_messages_keep_order() {
		let a = Rpc::<TestConfig>::new(1);
		let b = Rpc::<TestConfig>::new(2);
		let (tx, mut rx) = unbounded_channel();
		b.register_blocking_notification_handler(move |_src: u32, seen: Seen| {
			let tx = tx.clone();
			async move {
				let _ = tx.send(seen.0);
				Ok(())
			}
		});

		for i in 0..10 {
			a.notify(2, &Seen(i));
		}
		sleep(Duration::from_millis(50)).await;
		link(&a, &b);
		a.notify(2, &Seen(10));

		let mut got = Vec::new();
		while got.len() < 11 {
			got.push(
				timeout(WAIT, rx.recv())
					.await
					.expect("delivered")
					.expect("open"),
			);
		}
		assert_eq!(got, (0..=10).collect::<Vec<_>>());
	}

	#[tokio::test]
	async fn forward_failure_completes_the_right_request() {
		let (x, n) = linked();
		n.register_request_handler(false, |_src: u32, ping: Ping| async move {
			sleep(Duration::from_millis(200)).await;
			Ok(ping.0 + 1)
		});
		sleep(Duration::from_millis(50)).await;
		{
			let mut inner = x.inner.write().expect("write");
			let events = inner.set.advertised(2, 99, Rtt(0), vec![99]);
			inner.apply(events);
		}
		let to_n = tokio::spawn({
			let x = x.clone();
			async move { x.request(2, Ping(1)).await }
		});
		sleep(Duration::from_millis(20)).await;
		let unreachable = timeout(WAIT, x.request(99, Ping(1)))
			.await
			.expect("forward failure reported");
		assert!(unreachable.is_err());
		let answer = timeout(WAIT, to_n).await.expect("answered").expect("joined");
		assert_eq!(answer.expect("response"), 2);
	}

	fn unlink(a: &Rpc<TestConfig>, b: &Rpc<TestConfig>) {
		a.remove_direct(b.me());
		b.remove_direct(a.me());
	}
	fn has(rpc: &Rpc<TestConfig>, address: u32) -> bool {
		rpc.inner.read().expect("read").set.has(&address)
	}
	const SETTLE: Duration = Duration::from_millis(100);

	#[tokio::test]
	async fn no_route_to_self() {
		let a = Rpc::<TestConfig>::new(1);
		let b = Rpc::<TestConfig>::new(2);
		let c = Rpc::<TestConfig>::new(3);
		link(&a, &b);
		link(&b, &c);
		sleep(SETTLE).await;
		assert!(!has(&a, 1) && !has(&b, 2) && !has(&c, 3));
	}

	#[tokio::test]
	async fn dropped_peer_takes_its_subtree() {
		let a = Rpc::<TestConfig>::new(1);
		let b = Rpc::<TestConfig>::new(2);
		let e = Rpc::<TestConfig>::new(3);
		link(&a, &b);
		link(&a, &e);
		sleep(SETTLE).await;
		assert!(has(&e, 1) && has(&e, 2));
		unlink(&a, &e);
		sleep(SETTLE).await;
		assert!(!has(&e, 1) && !has(&e, 2));
		assert!(!has(&a, 3) && !has(&b, 3));
	}

	#[tokio::test]
	async fn vanished_node_leaves_cycle() {
		let a = Rpc::<TestConfig>::new(1);
		let b = Rpc::<TestConfig>::new(2);
		let c = Rpc::<TestConfig>::new(3);
		let d = Rpc::<TestConfig>::new(4);
		answering(&d);
		link(&a, &b);
		link(&b, &c);
		link(&c, &a);
		link(&d, &a);
		sleep(SETTLE).await;
		for rpc in [&a, &b, &c] {
			let answer = timeout(WAIT, rpc.request(4, Ping(1))).await.expect("answered");
			assert_eq!(answer.expect("response"), 2);
		}
		unlink(&d, &a);
		sleep(SETTLE).await;
		assert!(!has(&a, 4) && !has(&b, 4) && !has(&c, 4));
	}

	#[tokio::test]
	async fn isolated_node_forgets_cycle() {
		let a = Rpc::<TestConfig>::new(1);
		let b = Rpc::<TestConfig>::new(2);
		let c = Rpc::<TestConfig>::new(3);
		answering(&b);
		link(&a, &b);
		link(&b, &c);
		link(&c, &a);
		sleep(SETTLE).await;
		unlink(&a, &b);
		sleep(SETTLE).await;
		let answer = timeout(WAIT, a.request(2, Ping(1))).await.expect("answered");
		assert_eq!(answer.expect("response via c"), 2);
		unlink(&a, &c);
		sleep(SETTLE).await;
		assert!(!has(&a, 2) && !has(&a, 3));
	}

	#[tokio::test]
	async fn reconnect_keeps_subtree_reachable() {
		let user = Rpc::<TestConfig>::new(1);
		let agent = Rpc::<TestConfig>::new(2);
		let plugin = Rpc::<TestConfig>::new(3);
		answering(&plugin);
		link(&user, &agent);
		link(&agent, &plugin);
		sleep(SETTLE).await;
		for _ in 0..3 {
			unlink(&user, &agent);
			link(&user, &agent);
		}
		let answer = timeout(WAIT, user.request(3, Ping(1))).await.expect("answered");
		assert_eq!(answer.expect("response"), 2);
		sleep(SETTLE).await;
		assert!(has(&user, 3) && has(&plugin, 1));
	}

	fn fake_peer(rpc: &Rpc<TestConfig>, address: u32) -> Port {
		let (ours, theirs) = connect();
		rpc.add_direct(address, ours, Rtt(0));
		theirs
	}
	fn learn(rpc: &Rpc<TestConfig>, from: u32, to: u32, rtt: u32) {
		let mut inner = rpc.inner.write().expect("write");
		let events = inner.set.advertised(from, to, Rtt(rtt), vec![to]);
		inner.apply(events);
	}
	async fn forwarded_rid(rx: &mut UnboundedReceiver<Bytes>, to: u32) -> RequestId {
		loop {
			let bytes = timeout(WAIT, rx.recv())
				.await
				.expect("forwarded")
				.expect("open");
			let (header, _) = TestConfig::decode_headers(bytes).expect("decodes");
			if let OpaquePacketWrapper::Request {
				receiver,
				response: Some(response),
				..
			} = header
			{
				if receiver == to {
					return response.rid;
				}
			}
		}
	}

	#[tokio::test]
	async fn forward_error_survives_route_withdrawal() {
		let r = Rpc::<TestConfig>::new(1);
		let m = Rpc::<TestConfig>::new(3);
		link(&r, &m);
		let Port {
			sender: n_tx,
			receiver: mut n_rx,
			abort_handle: _n_abort,
		} = fake_peer(&r, 2);
		sleep(SETTLE).await;
		learn(&r, 2, 99, 0);
		learn(&r, 3, 99, 5);
		let pending = tokio::spawn({
			let r = r.clone();
			async move { r.request(99, Ping(1)).await }
		});
		let rid = forwarded_rid(&mut n_rx, 99).await;
		{
			let mut inner = r.inner.write().expect("write");
			let events = inner.set.withdrawn(2, 99);
			inner.apply(events);
		}
		assert!(has(&r, 99));
		n_tx.send(TestConfig::encode_error_response(rid, 2, 1, "no route").message)
			.expect("open");
		let result = timeout(WAIT, pending).await.expect("completed").expect("joined");
		assert!(result.is_err());
	}

	#[tokio::test]
	async fn success_only_from_target() {
		let r = Rpc::<TestConfig>::new(1);
		let Port {
			sender: n_tx,
			receiver: mut n_rx,
			abort_handle: _n_abort,
		} = fake_peer(&r, 2);
		sleep(SETTLE).await;
		learn(&r, 2, 99, 0);
		let pending = tokio::spawn({
			let r = r.clone();
			async move { r.request(99, Ping(1)).await }
		});
		let rid = forwarded_rid(&mut n_rx, 99).await;
		n_tx.send(TestConfig::encode_response(rid.clone(), 2, 1, 41u64).message)
			.expect("open");
		sleep(SETTLE).await;
		assert!(!pending.is_finished());
		n_tx.send(TestConfig::encode_response(rid, 99, 1, 2u64).message)
			.expect("open");
		let result = timeout(WAIT, pending).await.expect("completed").expect("joined");
		assert_eq!(result.expect("response"), 2);
	}

	#[tokio::test]
	async fn request_id_wraps_within_js_safe_range() {
		let x = Rpc::<TestConfig>::new(1);
		let mut inner = x.inner.write().expect("write");
		inner.last_request_id = MAX_REQUEST_ID - 1;
		let (_a, a) = inner.request(99, Ping(1));
		let (_b, b) = inner.request(99, Ping(1));
		let (_c, c) = inner.request(99, Ping(1));
		inner.last_request_id = MAX_REQUEST_ID;
		let (_d, d) = inner.request(99, Ping(1));
		let ids: Vec<u64> = [&a, &b, &c, &d].iter().map(|g| g.rid.0).collect();
		assert_eq!(ids, vec![MAX_REQUEST_ID, 1, 2, 3]);
		assert_eq!(MAX_REQUEST_ID, 9_007_199_254_740_991);
	}
}
