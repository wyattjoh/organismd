// An ordinary Worker exporting the name of organism's scheduled entrypoint.
export class __OrganismScheduled {}

export default {
  fetch() {
    return new Response("reserved");
  },
};
