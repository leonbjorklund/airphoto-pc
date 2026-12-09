import { mount } from 'svelte';
import App from './App.svelte';
import './app.css';

if (import.meta.env.PROD) addEventListener('contextmenu', (event) => event.preventDefault());

mount(App, { target: document.getElementById('app')! });
