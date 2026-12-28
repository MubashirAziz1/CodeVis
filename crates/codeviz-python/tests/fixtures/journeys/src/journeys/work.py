from __future__ import annotations

from contextlib import contextmanager

import journeys

from .model import Order
from .store import Store


def helper() -> int:
    return 2


def validate(order: Order) -> None:
    if order.quantity > 100:
        raise ValueError("too many")


def total(order: Order) -> int:
    doubled = price(order) * 2
    if doubled > 1_000_000:
        raise OverflowError("overflow")
    return doubled


def price(order: Order) -> int:
    return order.quantity * 10


def small(_order: Order): ...


def large(order: Order):
    price(order)


def audit(_order: Order): ...


def audit_all(): ...


def pending() -> bool:
    return False


def drain(): ...


async def drain_later():
    drain()


async def notify(): ...


def ping(n: int) -> int:
    return journeys.recursion(max(n - 1, 0))


class Service:
    def __init__(self):
        self.store = Store.open()

    def run(self):
        self.store.fetch(7).finish()
        Service.log()

    @staticmethod
    def log(): ...


async def confirm(order: Order, id: int) -> None:
    if id == 0:
        raise ValueError("unconfirmed")
    validate(order)


def reject(order: Order) -> None:
    raise ValueError("rejected")


def fallback() -> Order:
    return Order(quantity=0, kind=0)


def wanted(order: Order) -> bool:
    return order.quantity > 0


@contextmanager
def session():
    store = Store.open()
    yield store
    drain()


class Timer:
    def __enter__(self):
        return self

    def __exit__(self, *_):
        drain()
