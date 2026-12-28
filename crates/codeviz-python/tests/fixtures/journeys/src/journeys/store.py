from __future__ import annotations

from .model import Order


class Store:
    @classmethod
    def open(cls) -> Store:
        return cls()

    def fetch(self, _id: int) -> Row:
        return Row()

    def load(self, id: int) -> Order:
        if id == 0:
            raise LookupError("missing")
        return Order(quantity=1, kind=0)

    async def refresh(self): ...


class Row:
    def finish(self): ...
