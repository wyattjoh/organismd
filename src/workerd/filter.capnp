@0x8fae3bd1dc760107;
# The external server that is an App's Outbound filter: workerd's `ExternalServer` with the option
# that nix/workerd-connect-tls.patch adds. workerd.capnp stays as released, because one more field
# there would change the bytes of every external server, and so the App Config of Apps without a
# filter.

using Workerd = import "workerd.capnp";

struct FilterServer {
  # Laid out as `ExternalServer` in its `http` form, which its data section says by being zero.

  address @0 :Text;
  http @1 :Workerd.HttpOptions;

  unused2 @2 :AnyPointer;
  unused3 @3 :AnyPointer;
  # Only the `https` and `tcp` forms have these.

  connectTlsOptions @4 :Workerd.TlsOptions;
  # `ExternalServer.connectTlsOptions @7`. If present, workerd starts the TLS of `connect()` inside
  # the server's tunnel, and these options say which certificates to trust.
}
