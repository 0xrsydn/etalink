// Reports what the worker sees, then one fetch of the site's own file.
fetch("data.json").then(
  (response) => postMessage({ origin: self.origin, status: response.status }),
  (error) => postMessage({ origin: self.origin, error: String(error) }),
);
