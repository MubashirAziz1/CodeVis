from typing import Annotated

from fastapi import Depends, Request

from .error import NotFound
from .models import NewOrder, NewUser, Order, OrderId, User, UserId
from .services import orders, users
from .store import Store


def current_store(request: Request) -> Store:
    return request.app.state.store


type State = Annotated[Store, Depends(current_store)]


async def health() -> str:
    return "ok"


async def get_user(store: State, id: UserId) -> User:
    return await users.find_user(store, id)


async def create_user(store: State, input: NewUser) -> User:
    return await users.register(store, input)


async def place_order(store: State, id: UserId, input: NewOrder) -> Order:
    return await orders.place(store, id, input)


async def reorder(store: State, id: OrderId) -> Order:
    previous = await store.order(id)
    if previous is None:
        raise NotFound("order")
    input = NewOrder(sku=previous.sku, quantity=previous.quantity)
    return await orders.place(store, previous.user_id, input)
