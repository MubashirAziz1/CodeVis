from dataclasses import dataclass
from typing import Protocol


@dataclass
class Order:
    quantity: int
    kind: int


class Shape(Protocol):
    def area(self) -> float: ...


class Circle:
    def area(self) -> float:
        return 3.14


class Square:
    def area(self) -> float:
        return 1.0
