use ntex::channel::mpsc::Receiver;

use nanocl_error::http::HttpResult;
use nanocl_error::http_client::HttpClientResult;

use nanocl_stubs::{
  generic::{GenericClause, GenericFilter},
  system::{BinaryInfo, Event, EventCondition, HostInfo},
};

use super::http_client::NanocldClient;

impl NanocldClient {
  /// Get the version of the daemon
  ///
  /// ## Example
  ///
  /// ```no_run,ignore
  /// use nanocld_client::NanocldClient;
  ///
  /// let client = NanocldClient::connect_to("http://localhost:8585", None);
  /// let res = client.get_version().await;
  /// ```
  pub async fn get_version(&self) -> HttpClientResult<BinaryInfo> {
    let res = self.send_get("/version", None::<String>).await?;
    Self::res_json(res).await
  }

  /// Read the latest completed inventory notification. A container-specific
  /// Docker update has a related workload and must not hide this marker.
  pub async fn latest_process_inventory_sync(
    &self,
  ) -> HttpClientResult<Option<Event>> {
    let filter = GenericFilter::new()
      .r#where("kind", GenericClause::Eq("normal".into()))
      .r#where("action", GenericClause::Eq("update".into()))
      .r#where("reason", GenericClause::Eq("state_sync".into()))
      .r#where(
        "actor",
        GenericClause::Contains(serde_json::json!({"Kind":"Process"})),
      )
      .r#where("related", GenericClause::IsNull)
      .limit(1);
    let query = Self::convert_query(Some(&filter))?;
    let res = self.send_get("/events", Some(query)).await?;
    let events = Self::res_json::<Vec<Event>>(res).await?;
    Ok(events.into_iter().find(Event::is_process_inventory_sync))
  }

  /// Stream daemon events until all requested stop conditions have matched.
  /// A truncated event is returned as a stream error.
  ///
  /// ## Example
  ///
  /// ```no_run,ignore
  /// use nanocld_client::NanocldClient;
  ///
  /// let client = NanocldClient::connect_to("http://localhost:8585", None);
  /// let mut stream = client.watch_events(None).await?;
  /// while let Some(event) = stream.next().await {
  ///  println!("{:?}", event);
  /// }
  /// ```
  pub async fn watch_events(
    &self,
    conditions: Option<Vec<EventCondition>>,
  ) -> HttpClientResult<Receiver<HttpResult<Event>>> {
    let res = self
      .send_post("/events/watch", conditions, None::<String>)
      .await?;
    Ok(Self::res_stream_strict(res).await)
  }

  /// Check if the daemon is running
  ///
  /// ## Example
  ///
  /// ```no_run,ignore
  /// use nanocld_client::NanocldClient;
  ///
  /// let client = NanocldClient::connect_to("http://localhost:8585", None);
  /// let res = client.ping().await;
  /// ```
  pub async fn ping(&self) -> HttpClientResult<()> {
    self.send_head("/_ping", None::<String>).await?;
    Ok(())
  }

  /// Get details about the host and docker daemon
  ///
  /// ## Example
  ///
  /// ```no_run,ignore
  /// use nanocld_client::NanocldClient;
  ///
  /// let client = NanocldClient::connect_to("http://localhost:8585", None);
  /// let info = client.info().await.unwrap();
  /// ```
  pub async fn info(&self) -> HttpClientResult<HostInfo> {
    let res = self.send_get("/info", None::<String>).await?;
    Self::res_json(res).await
  }
}

#[cfg(test)]
mod tests {
  use crate::ConnectOpts;

  use super::*;

  #[ntex::test]
  async fn get_version() {
    let client = NanocldClient::connect_to(&ConnectOpts {
      url: "http://nanocl.internal:8585".into(),
      ..Default::default()
    })
    .expect("Failed to create a nanocl client");
    let version = client.get_version().await;
    assert!(version.is_ok());
  }

  #[ntex::test]
  async fn inventory_lookup_excludes_container_specific_updates() {
    use nanocl_stubs::generic::GenericListQuery;
    use ntex::{http::StatusCode, web::types::Query};
    use serde_json::json;

    let (client, requests, _server) =
      crate::process::receipt_test::client_with_body(
        StatusCode::OK,
        None,
        None,
        Some(json!([])),
      );
    assert!(
      client
        .latest_process_inventory_sync()
        .await
        .unwrap()
        .is_none()
    );
    let requests = requests.lock().unwrap();
    assert_eq!(requests.len(), 1);
    let request = &requests[0];
    assert_eq!(request.method, "GET");
    assert!(request.path.ends_with("/events"));
    let query = Query::<GenericListQuery>::from_query(&request.query)
      .unwrap()
      .into_inner();
    let filter = GenericFilter::try_from(query).unwrap();
    assert_eq!(
      serde_json::to_value(filter).unwrap(),
      json!({
        "limit": 1,
        "where": {
          "kind": {"eq": "normal"},
          "action": {"eq": "update"},
          "reason": {"eq": "state_sync"},
          "actor": {"contains": {"Kind": "Process"}},
          "related": "is-null"
        }
      })
    );
  }

  #[ntex::test]
  async fn watch_events() {
    let client = NanocldClient::connect_to(&ConnectOpts {
      url: "http://nanocl.internal:8585".into(),
      ..Default::default()
    })
    .expect("Failed to create a nanocl client");
    let _stream = client.watch_events(None).await.unwrap();
    // Todo : find a way to test this on CI because it's limited to 2 threads
    // let _event = stream.next().await.unwrap();
  }

  #[ntex::test]
  async fn info() {
    let client = NanocldClient::connect_to(&ConnectOpts {
      url: "http://nanocl.internal:8585".into(),
      ..Default::default()
    })
    .expect("Failed to create a nanocl client");
    let info = client.info().await.unwrap();
    assert!(info.docker.containers.unwrap() > 0);
  }
}
