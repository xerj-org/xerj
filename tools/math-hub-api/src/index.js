import { handleRequest } from "./api.js";

export { handleRequest };

export default {
  fetch(request, env) {
    return handleRequest(request, env);
  },
};
