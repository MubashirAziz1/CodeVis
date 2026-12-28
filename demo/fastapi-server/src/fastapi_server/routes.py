from fastapi import FastAPI

from . import handlers
from .error import AppError, respond
from .store import Store


def router(store: Store) -> FastAPI:
    app = FastAPI()
    app.state.store = store
    app.add_exception_handler(AppError, respond)
    app.add_api_route("/health", handlers.health)
    app.add_api_route("/users", handlers.create_user, methods=["POST"])
    app.add_api_route("/users/{id}", handlers.get_user)
    app.add_api_route("/users/{id}/orders", handlers.place_order, methods=["POST"])
    app.add_api_route("/orders/{id}/reorder", handlers.reorder, methods=["POST"])
    return app
