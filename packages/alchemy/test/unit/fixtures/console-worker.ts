console.log("module evaluated");

export default {
  async fetch() {
    console.error("request failed\nat line two");
    console.warn("slow");
    return new Response("ok");
  },
};
