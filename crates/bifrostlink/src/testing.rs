use bytes::Bytes;
use serde::Serialize;
use tokio::sync::mpsc::unbounded_channel;

use crate::error::{ListenerForYourRequestHasBeenDeadError, ResponseError};
use crate::packet::OpaquePacketWrapper;
use crate::{AddressT, Config, Port, Rpc, Rtt};

#[derive(Debug)]
pub struct TestError(String);
impl std::fmt::Display for TestError {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		write!(f, "{}", self.0)
	}
}
impl From<ResponseError> for TestError {
	fn from(e: ResponseError) -> Self {
		TestError(e.0)
	}
}
impl From<TestError> for ResponseError {
	fn from(e: TestError) -> Self {
		ResponseError(e.0)
	}
}
impl From<serde_json::Error> for TestError {
	fn from(e: serde_json::Error) -> Self {
		TestError(e.to_string())
	}
}
impl From<ListenerForYourRequestHasBeenDeadError> for TestError {
	fn from(_: ListenerForYourRequestHasBeenDeadError) -> Self {
		TestError("listener dead".into())
	}
}
impl crate::error::ErrorT for TestError {}

impl AddressT for u32 {}

pub struct TestConfig;
impl Config for TestConfig {
	type Address = u32;
	type Error = TestError;
	type EncodedData = serde_json::Value;

	fn decode_headers(
		data: Bytes,
	) -> Result<(OpaquePacketWrapper<u32>, serde_json::Value), TestError> {
		let v: serde_json::Value = serde_json::from_slice(&data)?;
		let mut arr = match v {
			serde_json::Value::Array(a) => a,
			_ => return Err(TestError("expected [header, data]".into())),
		};
		let data = arr.pop().ok_or_else(|| TestError("no data".into()))?;
		let header = arr.pop().ok_or_else(|| TestError("no header".into()))?;
		Ok((serde_json::from_value(header)?, data))
	}

	fn decode_data<T: serde::de::DeserializeOwned>(
		data: serde_json::Value,
	) -> Result<T, TestError> {
		Ok(serde_json::from_value(data)?)
	}

	fn encode_data<T: Serialize>(headers: OpaquePacketWrapper<u32>, data: T) -> Bytes {
		let arr = serde_json::Value::Array(vec![
			serde_json::to_value(headers).expect("header"),
			serde_json::to_value(data).expect("data"),
		]);
		Bytes::from(serde_json::to_vec(&arr).expect("encode"))
	}
}

pub fn connect() -> (Port, Port) {
	let (a_out, mut a_out_rx) = unbounded_channel::<Bytes>();
	let (b_out, mut b_out_rx) = unbounded_channel::<Bytes>();
	// a_out carries A->B, b_out carries B->A.
	let port_a = Port::new(move |mut rx, tx| async move {
		loop {
			tokio::select! {
				msg = rx.recv() => match msg { Some(m) => { let _ = a_out.send(m); }, None => break },
				msg = b_out_rx.recv() => match msg { Some(m) => { let _ = tx.send(m); }, None => break },
			}
		}
	});
	let port_b = Port::new(move |mut rx, tx| async move {
		loop {
			tokio::select! {
				msg = rx.recv() => match msg { Some(m) => { let _ = b_out.send(m); }, None => break },
				msg = a_out_rx.recv() => match msg { Some(m) => { let _ = tx.send(m); }, None => break },
			}
		}
	});
	(port_a, port_b)
}

pub fn link(a: &Rpc<TestConfig>, b: &Rpc<TestConfig>) {
	let (pa, pb) = connect();
	a.add_direct(b.me(), pa, Rtt(0));
	b.add_direct(a.me(), pb, Rtt(0));
}

pub fn linked() -> (Rpc<TestConfig>, Rpc<TestConfig>) {
	let a = Rpc::<TestConfig>::new(1);
	let b = Rpc::<TestConfig>::new(2);
	link(&a, &b);
	(a, b)
}
