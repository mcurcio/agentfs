#!/usr/bin/env python3
"""A CSI driver of disks for ci/e2e-csi-disk.sh and ci/e2e-csi-disk-faults.sh,
and for nothing else.

A disk is a sparse file in a directory every node of the kind cluster shares,
and a node that stages it gives it a loop device: an ordinary block device, on
the one kernel all the nodes run on. It attaches a disk to whichever node is
asked for and blocks nothing, as many iSCSI drivers do. What it adds is a
witness:

  events       one line a call: <seconds> <node> <call> <disk>
  violations   one line each time a disk was about to be staged while a kernel
               still used it, on any node: two filesystems on one disk
  pause-<call> while this file is there, that call waits (after its line in
               events, before it does anything)
  storage-down while this file is there, no disk can be staged

With --faults a node puts a device-mapper device over the loop device,
agentfs-test-<node>-<disk>, and the filesystem on that: a test gives it a table
that hangs or fails, as storage that stopped answering, for that node alone. It
goes, like the loop device, once the kernel no longer uses it.
"""

import argparse
import fcntl
import os
import subprocess
import sys
import time
from concurrent import futures
from pathlib import Path

import grpc

import csi_pb2 as csi
import csi_pb2_grpc as rpc

NAME = "disk.test.agentfs"
LOOP_CTL_GET_FREE = 0x4C82
LOOP_MAJOR = 7


def run(*command):
    done = subprocess.run(command, capture_output=True, text=True)
    if done.returncode != 0:
        raise RuntimeError(f"{' '.join(command)}: {done.stderr.strip()}")
    return done.stdout.strip()


def mapper(*command):
    """ci/lib.sh is the one home of device-mapper calls."""
    env = {**os.environ, "DM_DISABLE_UDEV": "1"}
    script = '. /driver/lib.sh; "$@"'
    done = subprocess.run(
        ["bash", "-c", script, "mapper", *command], capture_output=True, text=True, env=env
    )
    if done.returncode != 0:
        raise RuntimeError(f"{' '.join(command)}: {done.stderr.strip()}")


class Shared:
    def __init__(self, directory, node, faults):
        self.directory, self.node, self.faults = Path(directory), node, faults

    def image(self, disk):
        if "/" in disk or disk.startswith("."):
            raise RuntimeError(f"no disk {disk!r}")
        return self.directory / f"{disk}.img"

    def line(self, file, text):
        with open(self.directory / file, "a", encoding="utf-8") as out:
            out.write(text + "\n")
        print(file, text, flush=True)

    def call(self, name, disk):
        self.line("events", f"{time.time():.3f} {self.node} {name} {disk}")
        while (self.directory / f"pause-{name}").exists():
            time.sleep(0.2)

    def loops(self, disk):
        """The loop devices that have the disk, on every node."""
        found = run("losetup", "--noheadings", "--output", "NAME", "-j", str(self.image(disk)))
        return found.split()

    def still_used(self, disk):
        """`loops`, but for those that are only just going: a device over a
        loop device goes a moment after the last that had it open."""
        for _ in range(20 if self.faults else 0):
            loops = self.loops(disk)
            if not loops or any(self.open_over(loop) for loop in loops):
                return loops
            time.sleep(0.1)
        return self.loops(disk)

    @staticmethod
    def open_over(loop):
        """Whether a device over the loop device is open."""
        over = Path("/sys/block", Path(loop).name, "holders")
        try:
            names = [(holder / "dm/name").read_text().strip() for holder in over.iterdir()]
            return any(
                run("dmsetup", "info", "-c", "--noheadings", "-o", "open", name) != "0"
                for name in names
            )
        except (FileNotFoundError, RuntimeError):
            return False  # It went while it was asked.


# What iSCSI disks often come with, in KiB: far more than Linux's own 128.
READ_AHEAD_KIB = 4096


def attach_loop(image):
    """The other node's driver may take the free number first: ask again."""
    for _ in range(20):
        with open("/dev/loop-control", "rb") as control:
            number = fcntl.ioctl(control, LOOP_CTL_GET_FREE)
        device = f"/dev/loop{number}"
        if not os.path.exists(device):
            os.mknod(device, 0o660 | 0o060000, os.makedev(LOOP_MAJOR, number))
        if subprocess.run(["losetup", device, str(image)], capture_output=True).returncode == 0:
            run("blockdev", "--setra", str(READ_AHEAD_KIB * 2), device)
            return device
        time.sleep(0.1)
    raise RuntimeError(f"no loop device for {image}")


def mounted(path):
    return subprocess.run(["mountpoint", "-q", path]).returncode == 0


class Identity(rpc.IdentityServicer):
    def __init__(self, controller):
        self.controller = controller

    def GetPluginInfo(self, request, context):
        return csi.GetPluginInfoResponse(name=NAME, vendor_version="1")

    def GetPluginCapabilities(self, request, context):
        service = csi.PluginCapability.Service(
            type=csi.PluginCapability.Service.CONTROLLER_SERVICE
        )
        return csi.GetPluginCapabilitiesResponse(
            capabilities=[csi.PluginCapability(service=service)] if self.controller else []
        )

    def Probe(self, request, context):
        return csi.ProbeResponse()


class Controller(rpc.ControllerServicer):
    def __init__(self, shared):
        self.shared = shared

    def ControllerGetCapabilities(self, request, context):
        kind = csi.ControllerServiceCapability.RPC
        return csi.ControllerGetCapabilitiesResponse(
            capabilities=[
                csi.ControllerServiceCapability(rpc=kind(type=t))
                for t in (kind.CREATE_DELETE_VOLUME, kind.PUBLISH_UNPUBLISH_VOLUME)
            ]
        )

    def CreateVolume(self, request, context):
        self.shared.call("create", request.name)
        size = request.capacity_range.required_bytes or 1 << 30
        with open(self.shared.image(request.name), "ab") as image:
            image.truncate(size)
        return csi.CreateVolumeResponse(
            volume=csi.Volume(volume_id=request.name, capacity_bytes=size)
        )

    def DeleteVolume(self, request, context):
        self.shared.call("delete", request.volume_id)
        self.shared.image(request.volume_id).unlink(missing_ok=True)
        return csi.DeleteVolumeResponse()

    def ControllerPublishVolume(self, request, context):
        self.shared.call(f"attach-to-{request.node_id}", request.volume_id)
        return csi.ControllerPublishVolumeResponse()

    def ControllerUnpublishVolume(self, request, context):
        self.shared.call(f"detach-from-{request.node_id}", request.volume_id)
        return csi.ControllerUnpublishVolumeResponse()


class Node(rpc.NodeServicer):
    def __init__(self, shared):
        self.shared = shared

    def NodeGetInfo(self, request, context):
        return csi.NodeGetInfoResponse(node_id=self.shared.node)

    def NodeGetCapabilities(self, request, context):
        kind = csi.NodeServiceCapability.RPC
        return csi.NodeGetCapabilitiesResponse(
            capabilities=[csi.NodeServiceCapability(rpc=kind(type=kind.STAGE_UNSTAGE_VOLUME))]
        )

    def NodeStageVolume(self, request, context):
        disk, path = request.volume_id, request.staging_target_path
        if mounted(path):
            return csi.NodeStageVolumeResponse()
        self.shared.call("stage", disk)
        if loops := self.shared.still_used(disk):
            self.shared.line(
                "violations", f"{self.shared.node} stages {disk}, which {' '.join(loops)} still has"
            )
            raise RuntimeError(f"{disk} is still in use")
        if (self.shared.directory / "storage-down").exists():
            raise RuntimeError(f"{disk}: the storage does not answer")
        loop = device = attach_loop(self.shared.image(disk))
        over = f"agentfs-test-{self.shared.node}-{disk}" if self.shared.faults else None
        try:
            if over:
                sectors = run("blockdev", "--getsz", loop)
                mapper("dm_create", over, f"0 {sectors} linear {loop} 0")
                device = f"/dev/mapper/{over}"
                run("blockdev", "--setra", str(READ_AHEAD_KIB * 2), device)
            fs = request.volume_capability.mount.fs_type or "ext4"
            if subprocess.run(["blkid", "-p", device], capture_output=True).returncode == 2:
                run(f"mkfs.{fs}", "-q", device)
            os.makedirs(path, exist_ok=True)
            run("mount", "-t", fs, device, path)
        finally:
            # Mounted, it goes only once the kernel no longer uses it, whoever
            # unmounts it: a loop device there is a disk in use.
            if device != loop:
                mapper("dm_remove_on_close", over)
            run("losetup", "-d", loop)
        return csi.NodeStageVolumeResponse()

    def NodeUnstageVolume(self, request, context):
        disk, path = request.volume_id, request.staging_target_path
        self.shared.call("unstage", disk)
        if not context.is_active():
            # A driver that died with the call: nothing is unmounted.
            raise RuntimeError(f"{disk}: the kubelet that asked is gone")
        if mounted(path):
            run("umount", path)
        return csi.NodeUnstageVolumeResponse()

    def NodePublishVolume(self, request, context):
        path = request.target_path
        self.shared.call("publish", request.volume_id)
        if not mounted(path):
            os.makedirs(path, exist_ok=True)
            run("mount", "--bind", request.staging_target_path, path)
        return csi.NodePublishVolumeResponse()

    def NodeUnpublishVolume(self, request, context):
        path = request.target_path
        self.shared.call("unpublish", request.volume_id)
        if mounted(path):
            run("umount", path)
        if os.path.isdir(path):
            os.rmdir(path)
        return csi.NodeUnpublishVolumeResponse()


class Refusals(grpc.ServerInterceptor):
    """An exception is the call's answer, in its own words."""

    def intercept_service(self, continuation, details):
        handler = continuation(details)
        if handler is None or handler.unary_unary is None:
            return handler

        def answer(request, context):
            try:
                return handler.unary_unary(request, context)
            except (RuntimeError, OSError) as error:
                print(f"{details.method}: {error}", file=sys.stderr, flush=True)
                context.abort(grpc.StatusCode.INTERNAL, str(error))

        return grpc.unary_unary_rpc_method_handler(
            answer, handler.request_deserializer, handler.response_serializer
        )


def main():
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("role", choices=["controller", "node"])
    parser.add_argument("--node", required=True)
    parser.add_argument("--endpoint", default="/csi/csi.sock")
    parser.add_argument("--disks", default="/disks")
    parser.add_argument("--faults", action="store_true")
    args = parser.parse_args()
    shared = Shared(args.disks, args.node, args.faults)
    Path(args.endpoint).unlink(missing_ok=True)
    server = grpc.server(futures.ThreadPoolExecutor(16), interceptors=[Refusals()])
    rpc.add_IdentityServicer_to_server(Identity(args.role == "controller"), server)
    if args.role == "controller":
        rpc.add_ControllerServicer_to_server(Controller(shared), server)
    else:
        rpc.add_NodeServicer_to_server(Node(shared), server)
    server.add_insecure_port(f"unix://{args.endpoint}")
    server.start()
    server.wait_for_termination()


if __name__ == "__main__":
    main()
