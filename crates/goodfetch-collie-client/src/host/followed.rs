//! Followed-read stream (`OperationKind::Followed`, ADR 0102) driven through a
//! handle's [`Host`].

use std::future::IntoFuture as _;
use std::pin::Pin;
use std::task::{Context, Poll, ready};

use serde::Serialize;
use serde::de::DeserializeOwned;

use super::Host;
use crate::answer::Answer;
use crate::call::Reply;
use crate::error::Error;
use crate::event_stream::EventStream;
use crate::sync::Mutex;

type FollowParams<Id, P> = Box<dyn Fn(&Id, Option<u64>) -> P + Send + Sync>;

impl<Id> Host<Id> {
    /// Follows a coalescing read (`OperationKind::Followed`, ADR 0102): the
    /// first read sends `after: None`, each next read sends the last value's
    /// `position` once the caller polls again, until a value whose `last` is
    /// `true`.
    pub(crate) fn follow<T, P>(
        &self,
        method: &'static str,
        params: impl Fn(&Id, Option<u64>) -> P + Send + Sync + 'static,
        position: impl Fn(&T) -> u64 + Send + Sync + 'static,
        last: impl Fn(&T) -> bool + Send + Sync + 'static,
    ) -> EventStream<Answer<T>>
    where
        Id: Clone + Send + Sync + Unpin + 'static,
        T: DeserializeOwned + Send + Sync + 'static,
        P: Serialize + Send + 'static,
    {
        EventStream::from_items(FollowedHost {
            host: self.clone(),
            method,
            params: Box::new(params),
            position: Box::new(position),
            last: Box::new(last),
            after: None,
            read: None,
            ended: false,
        })
    }
}

/// A followed read (`OperationKind::Followed`, ADR 0102) driven through a
/// handle's [`Host`].
struct FollowedHost<Id, T, P> {
    host: Host<Id>,
    method: &'static str,
    params: FollowParams<Id, P>,
    position: Box<dyn Fn(&T) -> u64 + Send + Sync>,
    last: Box<dyn Fn(&T) -> bool + Send + Sync>,
    after: Option<u64>,
    /// The lock only makes the stream `Sync`: the read is polled through
    /// `get_mut`, never locked.
    read: Option<Mutex<Reply<Answer<T>>>>,
    ended: bool,
}

impl<Id, T, P> futures_core::Stream for FollowedHost<Id, T, P>
where
    Id: Clone + Send + Sync + Unpin + 'static,
    T: DeserializeOwned + Send + Sync + 'static,
    P: Serialize + Send + 'static,
{
    type Item = Result<Answer<T>, Error>;

    fn poll_next(self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let following = self.get_mut();
        if following.ended {
            return Poll::Ready(None);
        }
        let read = following.read.get_or_insert_with(|| {
            let params = (following.params)(following.host.id(), following.after);
            let call = if following.after.is_none() {
                following.host.call(following.method, params)
            } else {
                // Once opened on a live handle, subsequent `after` polls continue
                // to reach the engine even if the handle or Run closed locally so
                // the follower receives the engine's terminal `last: true` state.
                following.host.run.open_call(following.method, Ok(params))
            };
            Mutex::new(call.into_future())
        });
        let answer = ready!(read.get_mut().as_mut().poll(context));
        following.read = None;
        match &answer {
            Ok(value) if !(following.last)(value) => {
                following.after = Some((following.position)(value));
            }
            _ => following.ended = true,
        }
        Poll::Ready(Some(answer))
    }
}
