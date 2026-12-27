"""Loads vLLM's own scheduler from a source checkout, without its dependencies.

The scheduler, the request, the queues and the KV cache manager are the
unmodified files of vLLM 0.35.0. Everything else they import, such as torch,
is replaced by inert stand-ins, so no GPU, model or installation is needed.
What a model would generate is supplied by the test.
"""

from __future__ import annotations

import hashlib
import importlib.abc
import importlib.machinery
import importlib.metadata
import importlib.util
import sys
from collections import UserList
from contextlib import nullcontext
from pathlib import Path
from types import ModuleType, SimpleNamespace
from typing import TypeVar

REAL = {
    "vllm.outputs",
    "vllm.utils.gc_utils",
    "vllm.utils.math_utils",
    "vllm.v1.core.block_pool",
    "vllm.v1.core.encoder_cache_manager",
    "vllm.v1.core.kv_cache_coordinator",
    "vllm.v1.core.kv_cache_manager",
    "vllm.v1.core.kv_cache_utils",
    "vllm.v1.core.sched.async_scheduler",
    "vllm.v1.core.sched.interface",
    "vllm.v1.core.sched.output",
    "vllm.v1.core.sched.pp_utils",
    "vllm.v1.core.sched.request_queue",
    "vllm.v1.core.sched.scheduler",
    "vllm.v1.core.sched.utils",
    "vllm.v1.core.single_type_kv_cache_manager",
    "vllm.v1.engine",
    "vllm.v1.kv_cache_interface",
    "vllm.v1.request",
}
REPLACED = {"vllm", "torch", "numpy", "msgspec", "typing_extensions"}


class _InertType(type):
    """Any attribute exists, so annotations and constants resolve."""

    def __getattr__(cls, name: str):
        if name.startswith("__"):
            raise AttributeError(name)
        return _inert(name)

    def __bool__(cls) -> bool:
        return False

    def __iter__(cls):
        return iter(())


def _inert(name: str) -> type:
    def ignore(self, *args, **kwargs) -> None:
        pass

    def attribute(self, name: str):
        if name.startswith("__"):
            raise AttributeError(name)
        return lambda *args, **kwargs: None

    methods = {
        "__init__": ignore,
        "__getattr__": attribute,
        "__bool__": lambda self: False,
        "__class_getitem__": classmethod(lambda cls, item: cls),
    }
    return _InertType(name, (), methods)


class _InertModule(ModuleType):
    __path__: list[str] = []

    def __getattr__(self, name: str):
        if name.startswith("__"):
            raise AttributeError(name)
        value = _inert(name)
        setattr(self, name, value)
        return value


class _Struct:
    """Stands in for msgspec.Struct: fields by position or name."""

    def __init_subclass__(cls, **options) -> None:
        pass

    def __init__(self, *args, **kwargs) -> None:
        fields = [f for c in reversed(type(self).__mro__) for f in vars(c).get("__annotations__", {})]
        for name, value in [*zip(fields, args), *kwargs.items()]:
            setattr(self, name, value)


class _View(UserList):
    """Stands in for ConstantList: shows the list it was given, live."""

    def __init__(self, items: list) -> None:
        self.data = items


class _Finder(importlib.abc.MetaPathFinder, importlib.abc.Loader):
    def __init__(self, root: Path) -> None:
        self._root = root

    def find_spec(self, name, path=None, target=None):
        if name in REAL:
            base = self._root.joinpath(*name.split("."))
            package = base / "__init__.py"
            file = package if package.exists() else base.with_suffix(".py")
            return importlib.util.spec_from_file_location(
                name, file, submodule_search_locations=[] if file == package else None
            )
        if name.split(".")[0] in REPLACED:
            return importlib.machinery.ModuleSpec(name, self, is_package=True)
        return None

    def create_module(self, spec):
        module = _InertModule(spec.name)
        if spec.name == "msgspec":
            module.Struct = _Struct
            module.field = lambda default=None, **options: default
        if spec.name == "typing_extensions":
            module.TypeVar = lambda name, *args, default=None, **options: TypeVar(
                name, *args, **options
            )
        if spec.name == "vllm.v1.token_buffer":
            module.TokenBuffer = list
            module.extend_from_slice = lambda to, items, *at: to.extend(items[slice(*at)])
            module.token_slice = lambda items, *at: items[slice(*at)]
        if spec.name == "vllm.v1.utils":
            module.record_function_or_nullcontext = nullcontext
            module.ConstantList = _View
        if spec.name == "vllm.utils":
            module.length_from_prompt_token_ids_or_embeds = lambda ids, embeds: len(ids)
        if spec.name == "vllm.v1.structured_output.request":
            module.StructuredOutputRequest = SimpleNamespace(
                from_sampling_params=lambda params: None
            )
        if spec.name == "vllm.platforms":
            module.current_platform = SimpleNamespace(
                get_device_name=lambda: "a-gpu", is_xpu=lambda: False
            )
        if spec.name == "vllm.sampling_params":
            module.SamplingParams = SamplingParams
        return module

    def exec_module(self, module) -> None:
        pass


class Settings(SimpleNamespace):
    """vLLM settings: whatever is not given is off."""

    def __getattr__(self, name: str):
        if name.startswith("__"):
            raise AttributeError(name)
        return None


class SamplingParams(Settings):
    def __init__(self, max_tokens: int) -> None:
        super().__init__(max_tokens=max_tokens, min_tokens=0, stop_token_ids_set=set())


# Git blob ids in vLLM 0.35.0 of the two files the plugin builds on.
PINNED = {
    "scheduler.py": "e27b0ab855abf1151c8001f0a75ffd00b735bb65",
    "async_scheduler.py": "142c82e84c918ac521f6f9b3a535632ed8c25034",
}


def _blob_id(file: Path) -> str:
    data = file.read_bytes().replace(b"\r\n", b"\n")
    return hashlib.sha1(b"blob %d\0" % len(data) + data).hexdigest()


def install(root: Path, version: str = "0.35.0") -> None:
    """Makes `import vllm...` load from the checkout at `root`."""
    for name, blob in PINNED.items():
        file = root / "vllm/v1/core/sched" / name
        if not file.exists() or _blob_id(file) != blob:
            raise SystemExit(f"{file} is not the one of vLLM 0.35.0")
    sys.meta_path.insert(0, _Finder(root))
    installed = importlib.metadata.version
    importlib.metadata.version = lambda name: version if name == "vllm" else installed(name)
