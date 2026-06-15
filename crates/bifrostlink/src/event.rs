use crate::{
	connection::{ConnectionEnding, ConnectionMessage},
	packet::OutgoingMessage,
};

pub enum RootEvent<Address> {
	ConnectionMessage(ConnectionMessage<Address>),
	ConnectionEnding(ConnectionEnding<Address>),

	OutgoingMessage(OutgoingMessage<Address>),

	NotifyConnectionWaiters(Address),
}
macro_rules! fr {
    ($($ident:ident),+) => {$(
        impl<Address> From<$ident<Address>> for RootEvent<Address> {
            fn from(v: $ident<Address>) -> Self {
                Self::$ident(v)
            }
        }
    )+};
}

fr!(ConnectionMessage, ConnectionEnding, OutgoingMessage);
