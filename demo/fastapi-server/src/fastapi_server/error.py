from fastapi import Request
from fastapi.responses import JSONResponse


class AppError(Exception):
    def status(self) -> int:
        raise NotImplementedError

    def message(self) -> str:
        raise NotImplementedError

    def into_response(self) -> JSONResponse:
        body = {"error": self.message()}
        return JSONResponse(body, status_code=self.status())


class NotFound(AppError):
    def __init__(self, what: str) -> None:
        super().__init__(what)
        self.what = what

    def status(self) -> int:
        return 404

    def message(self) -> str:
        return f"{self.what} not found"


class Invalid(AppError):
    def __init__(self, reason: str) -> None:
        super().__init__(reason)
        self.reason = reason

    def status(self) -> int:
        return 422

    def message(self) -> str:
        return self.reason


async def respond(_request: Request, error: AppError) -> JSONResponse:
    return error.into_response()
