import asyncio
from itertools import count
from typing import Self

from .models import Order, OrderId, User, UserId


class Store:
    def __init__(self, users: dict[UserId, User], next_id: int) -> None:
        self.users = users
        self.orders: dict[OrderId, Order] = {}
        self.ids = count(next_id)
        self.lock = asyncio.Lock()

    @classmethod
    def seeded(cls) -> Self:
        ada = User(id=1, name="Ada", email="ada@example.com")
        return cls({ada.id: ada}, next_id=2)

    async def user(self, id: UserId) -> User | None:
        async with self.lock:
            return self.users.get(id)

    async def order(self, id: OrderId) -> Order | None:
        async with self.lock:
            return self.orders.get(id)

    async def email_taken(self, email: str) -> bool:
        async with self.lock:
            return any(user.email == email for user in self.users.values())

    async def insert_user(self, name: str, email: str) -> User:
        user = User(id=self.next_id(), name=name, email=email)
        async with self.lock:
            self.users[user.id] = user
        return user

    async def insert_order(
        self, user_id: UserId, sku: str, quantity: int, total_cents: int
    ) -> Order:
        order = Order(
            id=self.next_id(),
            user_id=user_id,
            sku=sku,
            quantity=quantity,
            total_cents=total_cents,
        )
        async with self.lock:
            self.orders[order.id] = order
        return order

    def next_id(self) -> int:
        return next(self.ids)
