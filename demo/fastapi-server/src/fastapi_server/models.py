from dataclasses import dataclass

type UserId = int
type OrderId = int


@dataclass
class User:
    id: UserId
    name: str
    email: str


@dataclass
class Order:
    id: OrderId
    user_id: UserId
    sku: str
    quantity: int
    total_cents: int


@dataclass
class NewUser:
    name: str
    email: str


@dataclass
class NewOrder:
    sku: str
    quantity: int
