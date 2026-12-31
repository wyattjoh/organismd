# Wire-compatible excerpt of workerd 1.20261201.1 server/cluster/frames.capnp.
# Copyright (c) 2026 Cloudflare, Inc. Apache-2.0.
@0xf699edadaece33b7;

enum SnapshotJustification {
  unknown @0;
  clientRequested @1;
  pointInTimeRecovery @2;
  snapshotFallback @3;
  lostAndFoundRecovery @4;
  coldStartMitigation @5;
  cleanShutdown @6;
  test @7;
  srsTools @8;
  localOnly @9;
}

struct SnapshotHeader {
  session @0 :UInt32;
  frame @1 :UInt32;
  lanes @2 :List(Lane);

  struct Lane {
    name @0 :Text;
    union {
      deleted @1 :Void;
      sqlite :group {
        databaseSize @2 :UInt64;
        walSize @3 :UInt64;
        walBaseOffset @6 :UInt64;
        walShiftOffset @7 :UInt64;
      }
      journal :group {
        size @4 :UInt64;
        offset @5 :UInt64;
      }
      replicaInformation :group {
        size @8 :UInt64;
      }
    }
  }

  logBytesSinceLastSnapshot @3 :UInt64;
  continueFromSession @4 :UInt32 = 0xffffffff;
  continueFromSequence @5 :UInt32;
  justification @6 :SnapshotJustification;
}
