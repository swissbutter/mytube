use zbus::blocking::{Connection, Proxy};

const SERVICE: &str = "org.kde.Solid.PowerManagement";
const POLICY_AGENT: &str = "org.kde.Solid.PowerManagement.PolicyAgent";
const CHANGE_SCREEN_SETTINGS: u32 = 4;

pub struct DisplayInhibit {
    proxy: Proxy<'static>,
    cookie: u32,
}

impl DisplayInhibit {
    pub fn new() -> zbus::Result<Self> {
        let connection = Connection::session()?;
        let proxy = Proxy::new_owned(
            connection,
            SERVICE,
            "/org/kde/Solid/PowerManagement/PolicyAgent",
            POLICY_AGENT,
        )?;
        let cookie = proxy.call(
            "AddInhibition",
            &(CHANGE_SCREEN_SETTINGS, "MyTube", "Fullscreen viewing"),
        )?;
        Ok(Self { proxy, cookie })
    }
}

impl Drop for DisplayInhibit {
    fn drop(&mut self) {
        let result: zbus::Result<()> = self.proxy.call("ReleaseInhibition", &(self.cookie,));
        if let Err(error) = result {
            eprintln!("Could not release display idle inhibition: {error}");
        }
    }
}
