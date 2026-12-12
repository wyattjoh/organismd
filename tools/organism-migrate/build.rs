fn main() {
    println!("cargo:rerun-if-changed=snapshot.capnp");
    capnpc::CompilerCommand::new()
        .file("snapshot.capnp")
        .run()
        .expect("compile workerd snapshot schema");
}
