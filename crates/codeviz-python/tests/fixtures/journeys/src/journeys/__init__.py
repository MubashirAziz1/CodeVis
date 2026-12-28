"""The functions of the Rust fixture (`crates/codeviz-rust/tests/fixtures/journeys`),
written as Python writes them. Each in `ENTRIES` is a journey entry with a golden
outline in `../../expected/`."""

import asyncio
from threading import Thread

from . import work
from .model import Order, Shape
from .store import Store


def evaluation_order():
    """Arguments are evaluated before the call that receives them; chains run left to right."""
    outer(inner(), work.helper())
    Store.open().fetch(1).finish()


def propagation(store: Store) -> int:
    """An exception raised in a callee ends the caller where it is called."""
    order = store.load(1)
    work.validate(order)
    return work.total(order)


def branching(order: Order) -> None:
    """Branches, early returns, and a match whose arms exit differently."""
    if order.quantity == 0:
        raise ValueError("empty")
    match order.kind:
        case 0:
            work.small(order)
        case 1:
            work.large(order)
        case _:
            raise ValueError("unknown kind")
    work.audit(order)


def looping(orders: list[Order]):
    """Loop bodies run repeatedly; the condition of a `while` runs every iteration."""
    for order in orders:
        work.price(order)
    while work.pending():
        work.drain()


def closures(orders: list[Order]) -> int:
    """Lambdas handed to `map` run during the call; spawned work runs concurrently; a
    stored lambda runs where it is called."""
    total = sum(map(lambda o: work.price(o), orders))
    Thread(target=lambda: work.drain()).start()
    later = lambda: work.audit_all()
    later()
    return total


async def asynchronous(store: Store):
    """`await` keeps order; `create_task` detaches."""
    await store.refresh()
    asyncio.create_task(work.drain_later())
    await work.notify()


def dispatch(shape: Shape, dynamic: Shape) -> float:
    """Dispatch through a protocol."""
    return shape.area() + dynamic.area()


def recursion(n: int) -> int:
    """Recursion is cut where a function is already on the stack."""
    return 0 if n == 0 else recursion(n - 1) + work.ping(n)


def fields():
    """Methods reached through fields and the class."""
    service = work.Service()
    service.run()


def outer(_a: int, _b: int): ...


def inner() -> int:
    return 1


async def awaited(store: Store, id: int) -> None:
    """An exception passes through an awaited call."""
    order = store.load(id)
    await work.confirm(order, id)


def recovered(store: Store) -> Order:
    """What a `try` catches ends there; what it does not goes on. Python only."""
    try:
        order = store.load(0)
        work.reject(order)
    except LookupError:
        order = work.fallback()
    finally:
        work.drain()
    return order


def managed(orders):
    """A context manager's body runs between its two halves; a comprehension is a loop.
    Python only."""
    with work.session() as store, work.Timer():
        store.fetch(1)
    return [work.price(order) for order in orders if work.wanted(order)]


async def together(store: Store):
    """`gather` runs what it is given at the same time. Python only."""
    await asyncio.gather(store.refresh(), work.notify())
