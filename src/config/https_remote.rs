use iroh::EndpointId;
use url::Url;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HttpsRemote {
    origin: String,
    coordinator: EndpointId,
}

impl HttpsRemote {
    // An HTTPS remote is configured as an origin plus the coordinator installation
    // id it must prove: `https://host[:port]#<coordinator-id>`.
    pub fn parse(address: &str) -> Result<Option<Self>, &'static str> {
        let trimmed = address.trim();
        if !trimmed.contains("://") {
            return Ok(None);
        }
        let url = Url::parse(trimmed).map_err(|_| "is not a valid HTTPS endpoint")?;
        if url.scheme() != "https" {
            return Err("must use https://");
        }
        if !url.has_host()
            || !url.username().is_empty()
            || url.password().is_some()
            || url.path() != "/"
            || url.query().is_some()
        {
            return Err(
                "must be an HTTPS origin without a path, credentials, query, or fragment beyond the coordinator ID",
            );
        }
        let fragment = url.fragment().ok_or(
            "must name the coordinator installation ID after #, as https://host#<coordinator-id>",
        )?;
        let coordinator = fragment
            .parse::<EndpointId>()
            .map_err(|_| "must end with the coordinator's 64-character installation ID after #")?;
        let mut origin = url;
        origin.set_fragment(None);
        let origin = origin.as_str().trim_end_matches('/').to_owned();
        Ok(Some(Self {
            origin,
            coordinator,
        }))
    }

    pub fn from_address(address: &str) -> Option<Self> {
        Self::parse(address).ok().flatten()
    }

    pub fn is_https(address: &str) -> bool {
        let trimmed = address.trim();
        trimmed.contains("://")
    }

    pub fn origin(&self) -> &str {
        &self.origin
    }

    pub fn coordinator(&self) -> EndpointId {
        self.coordinator
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use iroh::SecretKey;

    #[test]
    fn https_remote_names_an_origin_and_a_pinned_coordinator() {
        let id = SecretKey::generate().public().to_string();
        let address = format!("https://coordinator.example:8443#{id}");
        let remote = HttpsRemote::parse(&address).unwrap().unwrap();
        assert_eq!(remote.origin(), "https://coordinator.example:8443");
        assert_eq!(remote.coordinator().to_string(), id);
        assert!(
            HttpsRemote::parse("coordinator.example:25848")
                .unwrap()
                .is_none()
        );
        for bad in [
            format!("http://coordinator.example#{id}"),
            format!("https://user@coordinator.example#{id}"),
            format!("https://coordinator.example/path#{id}"),
            format!("https://coordinator.example?a=1#{id}"),
            "https://coordinator.example".to_owned(),
            "https://coordinator.example#not-an-endpoint".to_owned(),
        ] {
            assert!(HttpsRemote::parse(&bad).is_err(), "{bad}");
        }
    }
}
