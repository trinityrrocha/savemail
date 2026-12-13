//! The desktop runs cloud transfers off the window's thread.

use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, TryRecvError};

use mailcraft_net::cloud_backup::{self, Provider};
use mailcraft_ui_egui::{CloudLogin, CloudProvider, DownloadedMailbox, Services};

type Download = (String, Result<DownloadedMailbox, String>);

#[derive(Default)]
pub(crate) struct Transfers {
    download: Option<(String, Receiver<Download>)>,
    upload: Option<Receiver<Result<(), String>>>,
}

impl Transfers {
    pub(super) fn download(&mut self, auth: CloudLogin, root: PathBuf, ctx: egui::Context) -> Result<(), String> {
        if self.download.is_some() {
            return Err("a mailbox backup is already downloading".into());
        }
        let (mailbox, provider) = connect(auth);
        let (tx, rx) = mpsc::channel();
        let email = mailbox.clone();
        std::thread::Builder::new()
            .name("mail-backup-download".into())
            .spawn(move || {
                let result = cloud_backup::download(provider, &mailbox, &root, &mut |url| super::Desktop::default().open_url(url))
                    .map(|(path, retention_days)| DownloadedMailbox { path, retention_days });
                let _ = tx.send((mailbox, result));
                mailcraft_ui_egui::wake(&ctx);
            })
            .map_err(|e| e.to_string())?;
        self.download = Some((email, rx));
        Ok(())
    }

    pub(super) fn take_download(&mut self) -> Option<Download> {
        let (email, rx) = self.download.as_ref()?;
        let result = match rx.try_recv() {
            Ok(download) => download,
            Err(TryRecvError::Empty) => return None,
            Err(TryRecvError::Disconnected) => (email.clone(), Err("the backup download stopped unexpectedly".into())),
        };
        self.download = None;
        Some(result)
    }

    pub(super) fn upload(
        &mut self,
        login: CloudLogin,
        store: super::Store,
        account: mailcraft_engine::model::AccountConfig,
        ctx: egui::Context,
    ) -> Result<(), String> {
        if self.upload.is_some() {
            return Err("a mailbox backup is already uploading".into());
        }
        let (_, provider) = connect(login);
        let (tx, rx) = mpsc::channel();
        std::thread::Builder::new()
            .name("mail-backup-upload".into())
            .spawn(move || {
                let result = cloud_backup::upload(provider, &store, &account, &mut |url| super::Desktop::default().open_url(url));
                let _ = tx.send(result);
                mailcraft_ui_egui::wake(&ctx);
            })
            .map_err(|e| e.to_string())?;
        self.upload = Some(rx);
        Ok(())
    }

    pub(super) fn take_upload(&mut self) -> Option<Result<(), String>> {
        let result = match self.upload.as_ref()?.try_recv() {
            Ok(upload) => upload,
            Err(TryRecvError::Empty) => return None,
            Err(TryRecvError::Disconnected) => Err("the backup upload stopped unexpectedly".into()),
        };
        self.upload = None;
        Some(result)
    }
}

fn connect(auth: CloudLogin) -> (String, Provider) {
    let CloudLogin { mailbox, provider, login, password, otp } = auth;
    let provider = match provider {
        CloudProvider::OneDrive => Provider::OneDrive { login },
        CloudProvider::Mega => Provider::Mega { login, password, otp },
    };
    (mailbox, provider)
}
