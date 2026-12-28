import logging

from ..models import NewOrder, Order, UserId
from ..store import Store
from . import pricing, users, validation

log = logging.getLogger(__name__)


async def place(store: Store, user_id: UserId, input: NewOrder) -> Order:
    user = await users.find_user(store, user_id)
    quantity = validation.check_quantity(input.quantity)
    total_cents = pricing.quote(input.sku, quantity)
    order = await store.insert_order(user.id, input.sku, quantity, total_cents)
    log.info("placed order %s for user %s: %s", order.id, user.id, total_cents)
    return order
