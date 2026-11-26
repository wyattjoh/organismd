// An ordinary Worker hosting a Durable Object class under a dotted name, as
// Domain names a versioned view (`<Model>.<View>`).
class View {
  async version() {
    return "v1";
  }
}

export { View as "Model.View" };

export default {
  async fetch() {
    return new Response("ok");
  },
};
