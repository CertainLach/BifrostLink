use serde::{Deserialize, Serialize};

use crate::{notification, packet::RequestId, resource::ResourceId, route::Rtt, AddressT};

#[derive(Serialize, Deserialize, Debug)]
pub(crate) struct AddForwarded<Address> {
	pub(crate) to: Address,
	pub(crate) rtt: Rtt,
	pub(crate) path: Vec<Address>,
}

#[derive(Serialize, Deserialize, Debug)]
pub(crate) struct UpdateForwarded<Address> {
	pub(crate) to: Address,
	pub(crate) rtt: Rtt,
	pub(crate) path: Vec<Address>,
}

#[derive(Serialize, Deserialize)]
pub(crate) struct RemoveForwarded<Address> {
	pub(crate) to: Address,
}

#[derive(Serialize, Deserialize)]
pub struct CancelRequest {
	pub(crate) rid: RequestId,
}

#[derive(Serialize, Deserialize)]
pub(crate) struct ResourceDropped {
	pub(crate) id: ResourceId,
}

#[derive(Serialize, Deserialize)]
pub(crate) enum InternalNotification<Address> {
	AddForwarded(AddForwarded<Address>),
	UpdateForwarded(UpdateForwarded<Address>),
	RemoveForwarded(RemoveForwarded<Address>),
	CancelRequest(CancelRequest),
	ResourceDropped(ResourceDropped),
}
notification!((0x0000) InternalNotification<Address: AddressT>);
